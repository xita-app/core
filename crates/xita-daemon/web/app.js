// xita 웹 — xitad 가 /app/ 으로 내장 서빙한다. 데이터는 모두 데몬 API 로만 읽고 쓴다.
// 계약: docs/PORTFOLIO.md (포트폴리오·조언·수익·설정·provider) + /v1/ws/* (workspace 문서) + /v1/events

// ---- 토큰 -------------------------------------------------------------------

const TOKEN_KEY = 'xita.token'

/* 토큰 보관
 * 변경 전 정책: 주소 `#token=` 으로 받은 토큰을 탭 저장소(sessionStorage)에만 뒀다. 다른 기기에서 새 탭·북마크로 열면 토큰이 없었다.
 * 변경 후 정책: 이 기기 저장소(localStorage)에도 둔다. 토큰이 없으면 붙여 넣는 화면을 보인다. 401 이면 저장한 토큰을 지운다.
 * 변경 이유: Tailscale 로 다른 기기에서 xita 웹을 늘 열게 (소유자 제보 2026-11-03: "missing or wrong token").
 * 영향 범위: 브라우저 저장소의 `xita.token`. 데몬 토큰을 바꾸면 다시 넣어야 한다. */
function takeToken() {
  const m = location.hash.match(/(?:^#|&)token=([^&]+)/)
  if (m) {
    saveToken(decodeURIComponent(m[1]))
    const rest = location.hash.replace(/(^#|&)token=[^&]+/, '').replace(/^#&/, '#')
    history.replaceState(null, '', location.pathname + location.search + (rest && rest !== '#' ? rest : '#/home'))
  }
  // 이 맥·Tailscale 기기에서 열면 데몬이 페이지에 토큰을 넣어 준다 (주소만 쳐도 바로 열림)
  if (window.XITA_TOKEN) {
    saveToken(window.XITA_TOKEN)
    return window.XITA_TOKEN
  }
  try { return sessionStorage.getItem(TOKEN_KEY) || localStorage.getItem(TOKEN_KEY) } catch { return null }
}
function saveToken(t) {
  try { sessionStorage.setItem(TOKEN_KEY, t) } catch {}
  try { localStorage.setItem(TOKEN_KEY, t) } catch {}
}
function forgetToken() {
  try { sessionStorage.removeItem(TOKEN_KEY) } catch {}
  try { localStorage.removeItem(TOKEN_KEY) } catch {}
}

const token = takeToken()

// ---- API --------------------------------------------------------------------

class ApiError extends Error {
  /** `status` — 데몬이 돌려준 HTTP 상태 (연결 실패·검사 오류면 없음) */
  constructor(message, status) { super(message); this.status = status }
}

async function api(method, path, body) {
  const init = { method, headers: { Authorization: `Bearer ${token}` } }
  if (body !== undefined) {
    init.headers['Content-Type'] = 'application/json'
    init.body = JSON.stringify(body)
  }
  let res
  try {
    res = await fetch(path, init)
  } catch (e) {
    throw new ApiError('데몬에 연결하지 못했습니다')
  }
  if (res.status === 401) {
    forgetToken()
    setTimeout(() => location.reload(), 1500)
    throw new ApiError('토큰이 맞지 않습니다 — 토큰을 다시 넣는 화면으로 갑니다')
  }
  const text = await res.text()
  let obj = {}
  try { obj = text ? JSON.parse(text) : {} } catch { throw new ApiError(`응답을 읽지 못했습니다 (HTTP ${res.status})`) }
  if (!res.ok) throw new ApiError(obj.error || obj.message || `요청 실패 (HTTP ${res.status})`, res.status)
  if (obj.ok === false) throw new ApiError(obj.message || obj.code || '요청이 거절됐습니다')
  return obj
}

const get = (p) => api('GET', p)
const post = (p, b) => api('POST', p, b ?? {})
const put = (p, b) => api('PUT', p, b)
const del = (p) => api('DELETE', p)
const enc = encodeURIComponent

let opSeq = 0
async function applyOp(target, targetId, kind, fields, baseRevision = 0) {
  opSeq += 1
  const out = await post('/v1/ws/op', {
    op_id: `web-op-${Date.now()}-${opSeq}`,
    device_id: 'xita-web',
    target,
    target_id: targetId,
    base_revision: baseRevision,
    kind,
    fields: Object.entries(fields),
  })
  if (out.status === 'REJECTED') throw new ApiError(`거부됨: ${out.message || ''}`)
  if (out.status === 'CONFLICT') toast('다른 곳에서 먼저 고쳐서 어긋났습니다 — 결정할 일에 올렸습니다', 'error')
  return out
}

// ---- 표시 용어 (xita 데스크탑 Design.swift termStatus 와 같다) -------------------

const STATUS = {
  IDEA: '아이디어', PLAN: '계획', BUILD: '만드는 중', REVIEW: '리뷰 중', SHIP_READY: '출시 직전', SHIPPED: '출시됨',
  PAUSED: '잠시 멈춤', CANCELLED: '하지 않음', OPEN: '열림', VALIDATED: '검증됨', OUTDATED: '지난 것',
  DISPATCHED: '보냄', AWAITING_INPUT: '나를 기다림', RESULT_READY: '결과 확인 필요', WORKING: '작업 중',
  MERGED: '반영됨', CLOSED: '끝남', FAILED: '실패', PREPARING: '준비 중', READY: '제출 대기', SUBMITTED: '제출됨',
  RELEASED: '나갔음', ROLLED_BACK: '되돌림', CAPTURED: '담김', PROMOTED: '승격됨', ARCHIVED: '보관함', DISCARDED: '버림',
  PENDING: '내 판단 대기', APPROVED: '승인함', REJECTED: '거절함', PLANNED: '예정', ACTIVE: '진행', DONE: '완료',
  APPLIED: '실행함', EXPIRED: '만료', RUNNING: '실행 중', DRAFTING: '작성 중', CONFIRMED: '확정', ABANDONED: '중단',
  PRODUCTION: '운영 중', BETA: '베타', DEVELOPMENT: '개발 중', MAINTENANCE: '관리 모드', RETIRED: '은퇴',
  DEPRECATED: '중단', SUPERSEDED: '대체됨', MATURE: '유지', OK: '정상',
}
const term = (s) => STATUS[String(s || '').toUpperCase()] || s || '—'

function statusColor(s) {
  switch (String(s || '').toUpperCase()) {
    case 'SHIPPED': case 'DONE': case 'APPROVED': case 'ACTIVE': case 'MERGED': case 'RELEASED': case 'PRODUCTION': return 'var(--green)'
    case 'REVIEW': case 'SHIP_READY': case 'PENDING': case 'SUBMITTED': case 'PREPARING': case 'RESULT_READY': case 'BETA': return 'var(--orange)'
    case 'BUILD': case 'WORKING': case 'DEVELOPMENT': return 'var(--blue)'
    case 'PLAN': case 'READY': return 'var(--purple)'
    case 'MAINTENANCE': return 'var(--teal)'
    case 'BLOCKED': case 'CONFLICT': case 'AWAITING_INPUT': case 'FAILED': case 'EXPIRED': return 'var(--red)'
    case 'APPLIED': case 'CONFIRMED': return 'var(--green)'
    case 'RUNNING': case 'DRAFTING': return 'var(--blue)'
    default: return 'var(--gray)'
  }
}

const INSIGHT_KIND = {
  OBSERVATION: '관찰', INTERVIEW: '인터뷰', FOCUS_GROUP: '포커스 그룹', SECONDARY: '다른 곳에서 얻은 자료',
  DERIVED: '따져낸 것', RETRO: '회고', OPPORTUNITY: '기회', ASSUMPTION: '가정',
}

const APP_TYPES = [
  ['ANDROID', 'Android 앱'], ['IOS', 'iOS 앱'], ['MACOS', 'macOS 앱'], ['WEB', '웹 서비스'],
  ['SERVER', '서버'], ['CLI', '명령줄 도구'], ['LIBRARY', '라이브러리'], ['OTHER', '기타'],
]
const appTypeLabel = (t) => (APP_TYPES.find(([k]) => k === t) || [null, '종류 미정'])[1]

const ADVICE_KIND = { revenue: '수익', marketing: '마케팅', store: '스토어', pricing: '가격', feature: '기능', error: '오류', release: '출시', work: '작업' }
const IMPACT = { high: ['효과 큼', 'var(--red)'], medium: ['효과 중간', 'var(--orange)'], low: ['효과 작음', 'var(--gray)'] }

const EVENT_LABEL = {
  CHANGE_CREATED: '할 일 생성', CHANGE_APPROVED: '할 일 승인', CHANGE_SHIPPED: '할 일 출시', RELEASED: '출시',
  MAJOR_DECISION: '결정', INSIGHT_CREATED: '인사이트', PROPOSAL_CREATED: '제안', SHIP_BLOCKER: '출시 차단',
  APP_LOG: '앱 기록', STATUS_CHANGED: '상태 변경',
}

// ---- 도우미 -----------------------------------------------------------------

const esc = (v) => String(v ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]))
const unesc = (v) => v.replace(/&(amp|lt|gt|quot|#39);/g, (_, n) => ({ amp: '&', lt: '<', gt: '>', quot: '"', '#39': "'" }[n]))
const $ = (sel, root = document) => root.querySelector(sel)

function usd(n) {
  if (n == null || !Number.isFinite(n)) return '—'
  if (n === 0) return '$0'
  if (Math.abs(n) < 0.01) return '<$0.01'
  return '$' + n.toFixed(Math.abs(n) < 10 ? 2 : 0)
}
const int = (n) => (n == null ? '—' : Number(n).toLocaleString('ko-KR'))
const pct = (r, digits = 2) => (r == null ? '—' : (r * 100).toFixed(digits) + '%')

function delta(cur, prev) {
  if (cur == null || prev == null) return ''
  if (prev === 0) return cur > 0 ? '<span class="up">새로 발생</span>' : '<span class="muted">변화 없음</span>'
  const d = (cur - prev) / prev
  if (Math.abs(d) < 0.005) return '<span class="muted">지난주와 같음</span>'
  return `<span class="${d > 0 ? 'up' : 'down'}">${d > 0 ? '▲' : '▼'} ${Math.abs(d * 100).toFixed(0)}%</span> <span class="muted">지난주 대비</span>`
}

function ago(iso) {
  if (!iso) return null
  const t = Date.parse(iso)
  if (!Number.isFinite(t)) return null
  const s = (Date.now() - t) / 1000
  if (s < 60) return '방금'
  if (s < 3600) return `${Math.floor(s / 60)}분 전`
  if (s < 86400) return `${Math.floor(s / 3600)}시간 전`
  if (s < 86400 * 30) return `${Math.floor(s / 86400)}일 전`
  return new Date(t).toLocaleDateString('ko-KR')
}

const chip = (status, label) => `<span class="chip" style="--c:${statusColor(status)}">${esc(label ?? term(status))}</span>`

/* 목록 행의 최근 수정일시 (새, 2026-11-19)
 * 변경 전 정책: 항목 행은 ago() 만 써서 30일까지 'N일 전'으로 보였고, 작업보드·문서 목록·보고함 카드에는 시각이 없었다.
 * 변경 후 정책: xita 데스크탑 XUI.modified 와 같은 규칙 — 하루 안이면 상대 시각, 그보다 오래면 '11월 19일'(해가 다르면 '2025년 11월 19일').
 *   정확한 시각은 stamp() 로 title(도움말)에 붙인다.
 * 변경 이유: 할일·보고함·작업보드·기획·메모함·문서에 최근 수정일시 표시 (사용자 처리메모 2, 2026-11-19). 앱과 웹을 같이 맞춘다.
 * 영향 범위: 항목 행 표시만. ago() 는 분석 시각 등 다른 곳에서 그대로 쓴다. */
function modified(iso) {
  if (!iso) return null
  const t = Date.parse(iso)
  if (!Number.isFinite(t)) return null
  const gap = Date.now() - t
  if (gap < 86400000 && gap > -300000) return ago(iso)
  const d = new Date(t)
  return d.getFullYear() === new Date().getFullYear()
    ? `${d.getMonth() + 1}월 ${d.getDate()}일`
    : `${d.getFullYear()}년 ${d.getMonth() + 1}월 ${d.getDate()}일`
}

/** 도움말용 정확한 수정일시 "2026-11-19 14:32" */
function stamp(iso) {
  if (!iso) return null
  const t = Date.parse(iso)
  if (!Number.isFinite(t)) return null
  const d = new Date(t), p = (n) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

/** 행 부제에 붙일 "수정 …" 한 칸 (값이 없으면 null) */
const modifiedLabel = (iso) => { const m = modified(iso); return m ? `수정 ${m}` : null }

function slug(s) {
  const out = String(s).toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '')
  return out
}
const uniq = () => Date.now().toString(36) + Math.random().toString(36).slice(2, 5)

// ---- 아이콘 -----------------------------------------------------------------

const ICONS = {
  search: '<circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/>',
  activity: '<path d="M3 12h4l3-8 4 16 3-8h4"/>',
  doc: '<path d="M14 3H6a1 1 0 0 0-1 1v16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V8z"/><path d="M14 3v5h5"/>',
  home: '<path d="M3 10.5 12 3l9 7.5V20a1 1 0 0 1-1 1h-5v-6h-6v6H4a1 1 0 0 1-1-1z"/>',
  chart: '<path d="M4 20V10M10 20V4M16 20v-7M22 20H2"/>',
  branch: '<circle cx="6" cy="6" r="2"/><circle cx="6" cy="18" r="2"/><circle cx="18" cy="8" r="2"/><path d="M6 8v8M18 10c0 4-6 3-10 6.5"/>',
  gauge: '<path d="M4 18a8 8 0 1 1 16 0"/><path d="m12 18 4-6"/><circle cx="12" cy="18" r="1.2"/>',
  cpu: '<rect x="6" y="6" width="12" height="12" rx="2"/><path d="M9 2v4M15 2v4M9 18v4M15 18v4M2 9h4M2 15h4M18 9h4M18 15h4"/>',
  spark: '<path d="M12 3v4M12 17v4M3 12h4M17 12h4M6 6l2.5 2.5M15.5 15.5 18 18M6 18l2.5-2.5M15.5 8.5 18 6"/>',
  inbox: '<path d="M3 13h5l2 3h4l2-3h5M5 5h14l2 8v6a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1v-6z"/>',
  gear: '<circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.6 1.6 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.6 1.6 0 0 0-1.8-.3 1.6 1.6 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.6 1.6 0 0 0-1-1.5 1.6 1.6 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.6 1.6 0 0 0 .3-1.8 1.6 1.6 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.6 1.6 0 0 0 1.5-1 1.6 1.6 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.6 1.6 0 0 0 1.8.3H9a1.6 1.6 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.6 1.6 0 0 0 1 1.5 1.6 1.6 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.6 1.6 0 0 0-.3 1.8V9a1.6 1.6 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.6 1.6 0 0 0-1.5 1z"/>',
  ANDROID: '<path d="M6 10h12v7a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2zM6 10a6 6 0 0 1 12 0M8 4.5 9.5 7M16 4.5 14.5 7"/><circle cx="9.5" cy="7.8" r=".4"/><circle cx="14.5" cy="7.8" r=".4"/>',
  IOS: '<rect x="7" y="2.5" width="10" height="19" rx="2.5"/><path d="M11 18.5h2"/>',
  MACOS: '<rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/>',
  WEB: '<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"/>',
  SERVER: '<rect x="3" y="4" width="18" height="7" rx="1.5"/><rect x="3" y="13" width="18" height="7" rx="1.5"/><path d="M7 7.5h.01M7 16.5h.01"/>',
  CLI: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="m7 9 3 3-3 3M12 15h5"/>',
  LIBRARY: '<path d="M4 7.5 12 3l8 4.5v9L12 21l-8-4.5zM4 7.5l8 4.5 8-4.5M12 12v9"/>',
  OTHER: '<rect x="4" y="4" width="16" height="16" rx="3"/>',
  MULTI: '<path d="M12 3 3 7.5l9 4.5 9-4.5z"/><path d="m3 12 9 4.5 9-4.5"/><path d="m3 16.5 9 4.5 9-4.5"/>',
  tasks: '<path d="M9 6h11M9 12h11M9 18h11M4 6l1 1 2-2M4 12l1 1 2-2M4 18l1 1 2-2"/>',
  board: '<rect x="3" y="4" width="5" height="16" rx="1"/><rect x="10" y="4" width="5" height="11" rx="1"/><rect x="17" y="4" width="4" height="7" rx="1"/>',
  check: '<path d="M12 3 4 6v6c0 4.5 3.4 8 8 9 4.6-1 8-4.5 8-9V6z"/><path d="m8.5 12 2.5 2.5 4.5-5"/>',
  plan: '<path d="M14 3H6a1 1 0 0 0-1 1v16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V8z"/><path d="M14 3v5h5M9 13h6M9 17h4"/>',
  clip: '<path d="m20.5 11.5-8.4 8.4a5 5 0 0 1-7-7l8.4-8.4a3.3 3.3 0 0 1 4.7 4.7l-8.4 8.4a1.7 1.7 0 0 1-2.4-2.4l7.7-7.7"/>',
  stop: '<rect x="6.5" y="6.5" width="11" height="11" rx="2.2" fill="currentColor" stroke="none"/>',
  brain: '<path d="M9.5 3.5A2.5 2.5 0 0 0 7 6a2.8 2.8 0 0 0-2.5 3.2A3 3 0 0 0 4 14a3 3 0 0 0 2.5 4A2.8 2.8 0 0 0 9.5 20.5 2.5 2.5 0 0 0 12 18V6a2.5 2.5 0 0 0-2.5-2.5z"/><path d="M14.5 3.5A2.5 2.5 0 0 1 17 6a2.8 2.8 0 0 1 2.5 3.2A3 3 0 0 1 20 14a3 3 0 0 1-2.5 4 2.8 2.8 0 0 1-3 2.5A2.5 2.5 0 0 1 12 18"/><path d="M7 6a3 3 0 0 0 2 2.6M17 6a3 3 0 0 1-2 2.6M6.5 18A3 3 0 0 1 9 15M17.5 18a3 3 0 0 0-2.5-3"/>',
  bolt: '<path d="M13 3 5 13.5h6L10 21l8-10.5h-6z"/>',
  pencil: '<path d="M4 20h4L19.5 8.5a2.1 2.1 0 0 0-4-4L4 16z"/><path d="m14 6 4 4"/>',
  copy: '<rect x="8" y="8" width="12" height="12" rx="2"/><path d="M16 8V5a1 1 0 0 0-1-1H5a1 1 0 0 0-1 1v10a1 1 0 0 0 1 1h3"/>',
  tick: '<path d="m5 12.5 4.5 4.5L19 7.5"/>',
  x: '<path d="M6 6l12 12M18 6 6 18"/>',
  down: '<path d="M12 5v14M6 13l6 6 6-6"/>',
  up: '<path d="M12 19V5M6 11l6-6 6 6"/>',
  file: '<path d="M14 3H6a1 1 0 0 0-1 1v16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V8z"/><path d="M14 3v5h5"/>',
  menu: '<path d="M4 6h16M4 12h16M4 18h16"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  refresh: '<path d="M20 11a8 8 0 1 0-2.3 6.3"/><path d="M20 4.5V11h-6.5"/>',
  sidebar: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M15 4v16"/>',
  desk: '<path d="M4 13.5 6.5 5h11l2.5 8.5V19a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1z"/><path d="M4 13.5h4.5l1.5 2.5h4l1.5-2.5H20M9 9h6"/>',
  chat: '<path d="M21 11.5a8.5 8.5 0 0 1-8.5 8.5c-1.5 0-2.9-.4-4.1-1L3 20l1-5.4A8.5 8.5 0 1 1 21 11.5z"/>',
}
// 구성이 여럿(모노레포·여러 저장소)이면 종류 이름들을 잇고, 아이콘은 겹친 상자
const isMulti = (p) => (p?.components?.length || 0) > 1
function typeLabelOf(p) {
  if (!isMulti(p)) return appTypeLabel(p?.app_type)
  return [...new Set(p.components.map((c) => appTypeLabel(c.app_type)))].join(' · ')
}
const typeIconOf = (p) => (isMulti(p) ? 'MULTI' : p?.app_type || 'OTHER')

const icon = (name, cls = 'icon') =>
  `<svg class="${cls}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">${ICONS[name] || ICONS.OTHER}</svg>`

// ---- 차트 -------------------------------------------------------------------

function sparkline(values, w = 104, h = 30) {
  const vs = (values || []).map((v) => Number(v) || 0)
  if (vs.length < 2) return ''
  const max = Math.max(...vs)
  const step = w / (vs.length - 1)
  const pts = vs.map((v, i) => [i * step, max > 0 ? h - 2 - (v / max) * (h - 4) : h - 2])
  const line = pts.map(([x, y], i) => `${i ? 'L' : 'M'}${x.toFixed(1)},${y.toFixed(1)}`).join('')
  const area = `${line}L${w},${h}L0,${h}Z`
  const color = max > 0 ? 'var(--accent)' : 'var(--text-3)'
  return `<svg class="spark" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}" aria-hidden="true">
    <path d="${area}" fill="${color}" opacity=".12"/><path d="${line}" fill="none" stroke="${color}" stroke-width="1.5" stroke-linejoin="round"/></svg>`
}

/** 하루 막대 차트. rows: [{date, value}] 오래된 것부터 */
const tickUsd = (v) => (v === 0 ? '$0' : '$' + v.toFixed(v < 0.01 ? 4 : v < 1 ? 3 : 2).replace(/0+$/, '').replace(/\.$/, ''))

function barChart(rows, { height = 180, fmt = tickUsd } = {}) {
  const w = 960
  const padL = 44, padB = 22, padT = 8
  const max = Math.max(0, ...rows.map((r) => r.value))
  const top = niceMax(max)
  const innerW = w - padL - 4
  const innerH = height - padB - padT
  const bw = innerW / Math.max(rows.length, 1)
  const gap = Math.min(4, bw * 0.25)
  const ticks = [0, top / 2, top]
  let s = `<svg class="chart" viewBox="0 0 ${w} ${height}" role="img">`
  for (const t of ticks) {
    const y = padT + innerH - (top ? (t / top) * innerH : 0)
    s += `<line class="grid" x1="${padL}" x2="${w}" y1="${y}" y2="${y}"/>`
    s += `<text class="axis" x="${padL - 6}" y="${y + 3}" text-anchor="end">${esc(fmt(t))}</text>`
  }
  const every = Math.ceil(rows.length / 8)
  rows.forEach((r, i) => {
    const bh = top ? (r.value / top) * innerH : 0
    const x = padL + i * bw + gap / 2
    const y = padT + innerH - Math.max(bh, r.value > 0 ? 1.5 : 1)
    s += `<rect class="bar${r.value > 0 ? '' : ' zero'}" x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${Math.max(bw - gap, 1).toFixed(1)}" height="${Math.max(bh, r.value > 0 ? 1.5 : 1).toFixed(1)}" rx="2"><title>${esc(r.date)} · ${esc(fmt(r.value))}</title></rect>`
    const last = i === rows.length - 1 && (rows.length - 1) % every >= every / 2
    if (i % every === 0 || last) {
      s += `<text class="axis" x="${(x + (bw - gap) / 2).toFixed(1)}" y="${height - 6}" text-anchor="middle">${esc(String(r.date).slice(5).replace('-', '.'))}</text>`
    }
  })
  return s + '</svg>'
}

function niceMax(v) {
  if (v <= 0) return 1
  const p = Math.pow(10, Math.floor(Math.log10(v)))
  for (const m of [1, 2, 2.5, 5, 10]) if (m * p >= v) return m * p
  return 10 * p
}

function lastDates(n) {
  const out = []
  for (let k = n - 1; k >= 0; k--) {
    const d = new Date(Date.now() - k * 86400000)
    out.push(`${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`)
  }
  return out
}

// ---- 상태 -------------------------------------------------------------------

const state = {
  portfolio: null, // GET /v1/portfolio
  items: [], // /v1/ws/pull changes
  conflicts: [],
  taskShowAgent: false, // 할일 목록에 에이전트 기록(origin=agent)도 볼지 (기본은 내 할일만, 2026-11-27)
  memoShowAgent: false, // 메모함에 에이전트 메모(origin=agent)도 볼지 (기본은 내 메모만, 2026-12-12)
  advice: null, // report
  refreshing: false,
  analyzing: null, // product id | '*'
  transitions: new Map(),
  docs: new Map(),
  approvals: null, // GET /v1/approvals
  deployJob: null, // 지금 보는 배포 작업 id
  desk: null, // GET /v1/desk (보고함)
  deskBusy: new Set(), // 동작을 보내는 중인 카드 id (기록은 'k:'+key)
  deskErr: new Map(), // 카드 id → 실패 문구 (카드 안 빨간 글)
  deskOpen: new Set(), // 펼쳐 둔 접기 (근거·보고 전체·기록 자세히·신호)
  deskPanel: null, // 삭제 패널을 연 카드 id
  deskDraft: null, // 삭제 패널에 고른 이유·메모 {reason, note}
  usage: null, // GET /v1/usage (AI 사용량)
  usageBusy: false, // '새로 고침'으로 다시 읽는 중
  usageError: null, // AI 사용량을 못 읽은 까닭 (마지막 성공 값은 그대로 둔다)
}

const byType = (t) => state.items.filter((i) => i.type === t)
const item = (t, id) => state.items.find((i) => i.type === t && i.id === id)
const productName = (id) => state.portfolio?.products?.find((p) => p.id === id)?.name || item('products', id)?.name || id
/* 사람 큐 규칙 (변경, 2026-11-28): 에이전트 자기 기록(origin=agent)은 할 일·보드·작업탭·숫자에서 기본 숨김.
 * 출처 없는 옛 항목은 owner 로 본다. 할 일의 '에이전트 기록 보기' 토글(state.taskShowAgent)을 같이 따른다.
 * 변경 이유: 에이전트 작업이 사람 검토 큐에 쌓이는 것은 무의미 — 앱에는 사람이 직접 진행할 것만 (소유자 2026-11-28). */
/* (변경, 2026-12-09) 에이전트가 마친 일도 에이전트 기록으로 본다
 * 변경 전 정책: 소유자 할 일(origin=owner)은 에이전트가 마쳐도(작업 결과 문서가 있어도) 리뷰·출시 직전으로 목록·숫자에 남았다.
 * 변경 후 정책: 작업 결과(review) 문서가 있는 REVIEW·SHIP_READY 는 origin 과 상관없이 에이전트 기록처럼 '에이전트 기록 보기' 뒤로 숨긴다.
 *   자동 정리·자가 관리가 규칙으로 SHIPPED 로 닫으므로 닫히기 전의 짧은 틈만 해당한다. 앱 isAgentRecord·데몬 totals 와 같은 규칙.
 * 변경 이유: 에이전트가 마친 할 일은 규칙으로 닫는다 (사용자 결정 2026-12-09).
 * 영향 범위: ownerTask 를 쓰는 할 일·보드·작업탭·숫자. review 문서는 pull 이 이미 주는 type 'reviews' (필드 change, 없으면 id `{할 일}-r{n}`). */
let reviewedCache = { items: null, ids: new Set() }
function reviewedChanges() {
  if (reviewedCache.items !== state.items) {
    const ids = new Set()
    for (const r of state.items || []) {
      if (r.type !== 'reviews') continue
      const ch = r.fields?.change || (r.id.match(/^(.+)-r\d+$/) || [])[1]
      if (ch) ids.add(ch)
    }
    reviewedCache = { items: state.items, ids }
  }
  return reviewedCache.ids
}
const finishedByAgent = (c) => ['REVIEW', 'SHIP_READY'].includes(c.status) && reviewedChanges().has(c.id)
const ownerTask = (c) => state.taskShowAgent || ((c.fields?.origin || 'owner') !== 'agent' && !finishedByAgent(c))
/* 메모함도 사람 몫만 (새, 2026-12-12)
 * 변경 전 정책: 메모함은 product-idea 만 빼고 모든 메모를 보였다 — 에이전트가 작업하며 담은 일지 메모가 대부분을 차지했다.
 * 변경 후 정책: origin=agent 메모는 '에이전트 기록 보기'(state.memoShowAgent) 뒤로 숨긴다. 출처 없는 메모는 사람 몫. 사이드바 숫자도 같다.
 * 변경 이유: 앱·웹에는 사람이 보고 결정·관리할 것만 (사용자 2026-12-12). xita 데스크탑 InboxView 와 같은 규칙.
 * 영향 범위: 메모함 목록·사이드바 메모함 숫자. 메모 자체는 그대로다. */
const ownerMemo = (w) => state.memoShowAgent || (w.fields?.origin || 'owner') !== 'agent'

async function loadWorkspace() {
  const [pull, conf] = await Promise.all([get('/v1/ws/pull?cursor=0'), get('/v1/ws/conflicts').catch(() => ({ conflicts: [] }))])
  state.items = (pull.changes || []).map((c) => ({
    id: c.id, type: c.type, revision: c.revision || 0, name: c.name || c.id, status: c.status || '',
    product: c.product || '', kind: c.kind || '', updated_at: c.updated_at || null,
    // 목록이 이미 주는 필드를 그대로 둔다 — 카드 배지(실행 확인 필요)가 문서마다 getDoc 을 부르지 않게 (C2)
    fields: c.fields || {},
  }))
  const seen = new Set()
  state.conflicts = (conf.conflicts || []).filter((c) => !seen.has(c.target_id) && seen.add(c.target_id))
  state.docs.clear()
}

/** 지금 받는 중인 현황 (제품 채팅이 기다린다 — mountWorkspace 주석). 끝나면 null */
let portfolioPending = null
function loadPortfolio() {
  const p = get('/v1/portfolio').then((v) => { state.portfolio = v })
    .finally(() => { if (portfolioPending === p) portfolioPending = null })
  portfolioPending = p
  return p
}

async function loadAdvice() {
  const r = await get('/v1/portfolio/advice')
  state.advice = r.report || null
}

async function loadApprovals() {
  state.approvals = await get('/v1/approvals')
}

async function loadDesk() {
  state.desk = await get('/v1/desk')
}

/* 첫 화면 먼저 그리기 (변경, 2026-12-11)
 * 변경 전 정책: 처음 열 때 API 7개(현황 포함)가 모두 끝나야 화면을 그렸다. 가장 느린 현황(저장소 실측)이 '불러오는 중' 시간을 정했다.
 * 변경 후 정책: 처음 열 때는 현황(`/v1/portfolio`)을 따로 받는다. 나머지가 오면 바로 그리고, 현황이 늦게 오면 그때 다시 그린다
 *   (메뉴·창이 열려 있거나 입력 중이면 화면은 그대로 두고 사이드바만). 5분마다 다시 읽는 것은 전처럼 모두 받은 뒤 그린다.
 *   예외: 제품 채팅으로 열 때는 현황을 기다린 뒤 그린다 — 채팅 폴더(모노레포 맨 위)를 현황에서 알아내므로, 먼저 그리면
 *   다른 폴더로 열렸다가 바뀌며 이 탭에서 보던 대화 기억이 지워진다(새로고침 대화 복원이 깨짐).
 * 변경 이유: 웹 새로고침 첫 화면이 몇 초씩 걸렸다 (사용자 2026-12-11).
 * 영향 범위: 웹을 처음 열 때(새로고침 포함)의 그리기 순서. 받는 데이터·화면 내용은 그대로다. */
async function loadAll(withPortfolio = true, withDesk = true) {
  const jobs = [loadWorkspace(), loadAdvice(), loadApprovals(), loadRuns(), loadAutopilot()]
  if (withDesk) jobs.push(loadDesk())
  if (withPortfolio) jobs.push(loadPortfolio())
  const results = await Promise.allSettled(jobs)
  const bad = results.find((r) => r.status === 'rejected')
  if (bad) toast(bad.reason?.message || String(bad.reason), 'error')
}

/* 보고함 먼저 그리기 (변경, 2026-12-22)
 * 변경 전 정책: 보고함으로 열어도 할 일 전체 목록(압축해도 수백 KB)을 다 받은 뒤에야 그렸다. 메뉴로 다시 들어올 때도 이미 받은
 *   보고함을 두고 새로 받을 때까지 기다렸다.
 * 변경 후 정책: 보고함으로 열면 보고함 데이터만 오면 바로 그리고, 나머지가 오면 제품 이름·배지를 채워 다시 그린다.
 *   다시 들어올 때는 받아 둔 보고함을 바로 보이고, 뒤에서 받은 것이 달라졌을 때만 다시 그린다 (refreshDeskPage).
 * 변경 이유: 보고함 조회가 느리다, 특히 원격 접속 (사용자 2026-12-22).
 * 영향 범위: 웹 보고함을 여는 순서. 받는 데이터·화면 내용은 그대로다. */
async function bootLoad() {
  const portfolio = loadPortfolio().then(() => true, (e) => { toast(e.message || String(e), 'error'); return false })
  if (onDeskPage()) {
    const rest = loadAll(false, false)
    await render()
    await Promise.all([rest, portfolio])
    // 그사이 다른 화면으로 갔으면 그 화면을 다 받은 값으로 다시 그린다
    if (!onDeskPage()) await render()
    else if (deskQuiet()) paintDesk()
    else renderNav(route())
    return
  }
  await loadAll(false)
  // 제품 채팅은 폴더를 현황에서 알아낸다 — render() 의 채팅 판정과 같은 규칙
  const parts = route().slice(2).split('/').map(decodeURIComponent)
  if (parts[0] === 'p' && (parts[2] === 'chat' || (!parts[2] && wsMode.get(parts[1]) === 'chat'))) await portfolio
  const ready = !!state.portfolio
  await render()
  if (ready || !(await portfolio)) return
  // 5분 갱신과 같은 기준: 메뉴·창이 열려 있거나 입력 중이면 화면은 건드리지 않는다
  const a = document.activeElement
  const busy = document.getElementById('popmenu') || document.getElementById('modal') || (a && ['INPUT', 'TEXTAREA', 'SELECT'].includes(a.tagName))
  if (busy) renderNav(route())
  else render()
}

async function docFields(target, id) {
  const key = `${target}/${id}`
  if (state.docs.has(key)) return state.docs.get(key)
  const d = await get(`/v1/ws/doc/${enc(target)}/${enc(id)}`).catch(() => ({ fields: {}, body: '' }))
  const out = { fields: d.fields || {}, body: d.body || '' }
  state.docs.set(key, out)
  return out
}

async function transitionsFrom(status) {
  const k = String(status).toUpperCase()
  if (!state.transitions.has(k)) {
    const r = await get(`/v1/ws/transitions/${enc(k)}`).catch(() => ({ transitions: [] }))
    state.transitions.set(k, r.transitions || [])
  }
  return state.transitions.get(k)
}

// ---- 결정할 일 --------------------------------------------------------------

/* needsYou 제거 (변경, 2026-11-20)
 * 변경 전 정책: 위임 대기·충돌·승인 요청·판단 대기 제안·리뷰/출시 직전 할 일을 '승인·검토' 줄로 모아 보고함·홈에 보였다.
 * 변경 후 정책: 그 줄을 뺀다. 보고함 '결정할 것'은 제안 카드만 보인다.
 * 변경 이유: 앱·웹은 제품 관리 전용 — CLI가 알아서 처리·관리하는 승인·검토 신호는 볼 필요 없다 (사용자 2026-11-20).
 * 영향 범위: 보고함·홈 요약·숫자. 할 일 상태·위임·충돌 데이터 자체는 그대로(다른 화면이 쓴다). */

// ---- 사이드바 ---------------------------------------------------------------

/* 사이드바 (변경)
 * 변경 전 정책: '제안' 메뉴(#/advice)에 최신 보고서의 제안 수를 배지로 보였다.
 * 변경 후 정책: '보고함' 메뉴(#/desk)로 바꾸고, 배지는 결정할 것(제안) + 확인할 보고 수다 (결정할 것이 있으면 주황). 승인·검토 신호는 뺐다(2026-11-20).
 *   결정 수는 보고함 배지에 모이므로 '현황' 배지는 뺀다 (xita 데스크탑과 같다).
 * 변경 이유: 제안·보고를 한 곳에서 받고 결정하게 (소유자 2026-11-13).
 * 영향 범위: 사이드바 '보고함'·'현황' 배지. 다른 메뉴는 그대로. */
function renderNav(route) {
  const ps = (state.portfolio?.products || []).filter((p) => !p.archived)
  const decide = deskDecideCount()
  const deskN = decide + (state.desk?.counts?.reports || 0)
  // 메모함 목록과 같은 기준: 제품 아이디어(현황 카드에서 본다)·에이전트 메모는 세지 않는다
  const inbox = byType('workbench').filter((w) => w.kind !== 'product-idea' && ownerMemo(w) && !['promoted', 'archived', 'discarded'].includes(String(w.status).toLowerCase())).length
  const nav = (href, ic, label, badge, alert) => `
    <a class="nav-item${route.startsWith(href) ? ' active' : ''}" href="${href}">${icon(ic)}<span class="label">${esc(label)}</span>${badge ? `<span class="badge${alert ? ' alert' : ''}">${badge}</span>` : ''}</a>`
  let html = nav('#/home', 'home', '현황')
  const doingCount = byType('changes').filter((c) => ['BUILD', 'REVIEW', 'SHIP_READY'].includes(c.status) && ownerTask(c)).length
  html += nav('#/tasks', 'tasks', '할 일', doingCount || '')
  const runningRuns = (state.runs || []).filter((r) => !r.exited).length
  html += nav('#/board', 'board', '작업 보드', runningRuns || '')
  html += nav('#/plan', 'plan', '기획')
  html += nav('#/desk', 'desk', '보고함', deskN || '', decide > 0)
  html += nav('#/revenue', 'chart', '수익')
  html += nav('#/inbox', 'inbox', '메모함', inbox || '')
  html += nav('#/docs', 'doc', '문서')
  html += nav('#/activity', 'activity', '활동')
  html += nav('#/usage', 'gauge', 'AI 사용량')
  html += nav('#/search', 'search', '검색')
  html += nav('#/chat', 'chat', '전역 채팅')
  // 활동 중 에이전트 (제품 목록 위) — renderAgentNav 가 채운다
  html += '<div id="nav-agents"></div>'
  // 제품 목록 머리 오른쪽 + 는 맨 아래 '새 제품' 과 같은 창을 연다 (소유자 2026-11-04)
  html += `<div class="nav-label nav-label-row"><span>제품</span><button type="button" class="icon-btn sm" data-act="new-product" title="새 제품" aria-label="새 제품">${icon('plus', '')}</button></div>`
  for (const p of ps) {
    const flag = p.unreleased?.count ? '<span class="dot" style="--c:var(--orange)" title="미배포 변경 있음"></span>' : ''
    html += `<a class="nav-item${route.startsWith(`#/p/${p.id}`) ? ' active' : ''}" href="#/p/${enc(p.id)}">${icon(typeIconOf(p))}<span class="label">${esc(p.name)}</span>${flag}<button type="button" class="icon-btn sm nav-move" data-act="move-product" data-id="${esc(p.id)}" title="그룹 이동" aria-label="그룹 이동">⋯</button></a>`
  }
  if (!ps.length) html += `<div class="nav-item faint small">아직 제품이 없습니다</div>`
  const archived = (state.portfolio?.products || []).filter((p) => p.archived)
  if (archived.length) {
    html += `<details class="nav-archived"${route.startsWith('#/p/') && archived.some((p) => route.startsWith(`#/p/${p.id}`)) ? ' open' : ''}><summary class="nav-item faint small">보관됨 ${archived.length}</summary>${archived.map((p) => `<a class="nav-item${route.startsWith(`#/p/${p.id}`) ? ' active' : ''}" href="#/p/${enc(p.id)}">${icon(typeIconOf(p))}<span class="label faint">${esc(p.name)}</span></a>`).join('')}</details>`
  }
  html += `<div class="nav-item link" data-act="new-product" role="button">${icon('plan')}<span class="label">새 제품</span></div>`
  html += `<div class="nav-label"></div>` + nav('#/settings', 'gear', '설정')
  $('#nav').innerHTML = html
  renderAgentNav()
}

/* 사이드바 에이전트 섹션 (새, 2026-11-17) — xita 데스크탑과 같다
 * 변경 전 정책: 웹 사이드바에는 활동 중 에이전트가 없었다. 각 제품 채팅에 들어가야 그 에이전트가 도는지 알 수 있었다.
 * 변경 후 정책: 5초마다 /v1/sessions 를 읽어 지금 돌거나(busy) 최근 5분 안에 대화가 움직인 세션만 보여 준다.
 *   45초 안에 움직였거나 돌고 있으면 초록점, 그 외 주황점. 누르면 그 저장소에 이어진 제품의 채팅에서 그 세션을 열고,
 *   제품이 없으면 보고함 대화 보기(#/desk/chat)로 연다. 활동이 끝나면 목록에서 사라진다.
 * 변경 이유: 웹에도 에이전트 섹션이 없다 (소유자 2026-11-17). 데스크탑 AgentActivityStore 와 같은 규칙.
 * 영향 범위: 사이드바 표시만. 읽기 전용 — 세션 자체는 건드리지 않는다. */
let agentSessions = []
/// 사이드바 에이전트 목록을 한 번이라도 읽었나 — 첫 조회 전에는 빈 칸 대신 "불러오는 중" 을 보인다
let agentsLoaded = false
/** 세션 폴더가 어느 제품의 저장소 안인가 (데스크탑 productMatch 와 같은 규칙).
 *  맥의 /var·/tmp 는 /private/... 로 이어져 같은 폴더라 글자가 다를 수 있다 — /private 접두를 떼고 비교한다 */
function agentProduct(cwd) {
  if (!cwd) return null
  const norm = (p) => p.replace(/^\/private\//, '/')
  const c = norm(cwd)
  // 가장 구체적인(저장소 경로가 가장 긴) 매칭 — 공통 상위 폴더(모노레포 래퍼)에서 엉뚱한 제품을 고르지 않게
  let best = null
  for (const p of state.portfolio?.products || []) {
    const r = p.repo_path ? norm(p.repo_path) : ''
    if (!r) continue
    if (c === r || c.startsWith(r + '/') || r.startsWith(c + '/')) {
      if (!best || r.length > norm(best.repo_path).length) best = p
    }
  }
  return best
}
/* 답을 기다리는 대화는 목록에 남기고 표시한다 (변경, 2026-11-19, C8+D2)
 * 변경 전 정책: busy 또는 5분 안에 움직인 세션만 보였다. 질문·승인을 기다리는 대화는 기록이 멈춰 있으므로
 *   5분이 지나면 목록에서 사라졌고, 사람이 답해야 한다는 표시도 없었다.
 * 변경 후 정책: 데몬이 준 waiting(열린 카드 수)이 있으면 시각과 무관하게 남기고 "질문 대기"·"승인 대기" 배지를 붙인다.
 *   정렬은 대기 → 도는 중 → 최근 대화순으로 데스크탑 사이드바와 같다(웹은 지금까지 시각순이었다).
 * 변경 이유: 답을 기다리는 대화가 목록에서 사라져 멈춘 줄 몰랐다 (분석 C8·D2, 소유자 지시 2026-11-19).
 * 영향 범위: 사이드바 에이전트 목록의 포함 규칙·정렬·표시. 옛 데몬(waiting 없음)은 지금과 똑같이 보인다. */
function renderAgentNav() {
  const box = document.getElementById('nav-agents')
  if (!box) return
  const now = Date.now() / 1000
  const rows = agentSessions
    .filter((s) => s.id && !s.empty && (s.waiting > 0 || s.busy || (s.updated_at && now - s.updated_at < 300)))
    .sort((a, b) => ((b.waiting > 0) - (a.waiting > 0)) || ((b.busy === true) - (a.busy === true)) || (b.updated_at || 0) - (a.updated_at || 0))
  if (!rows.length) {
    box.innerHTML = agentsLoaded ? '' : '<div class="nav-label">에이전트</div><div class="loading small" style="padding:6px 12px">불러오는 중…</div>'
    return
  }
  box.innerHTML = `<div class="nav-label">에이전트 ${rows.length}</div>` + rows.map((s) => {
    const hot = s.busy || (s.updated_at && now - s.updated_at < 45)
    const folder = (s.cwd || '').split('/').filter(Boolean).pop() || '대화'
    const p = agentProduct(s.cwd)
    const href = p ? `#/p/${enc(p.id)}/chat/${enc(s.id)}` : `#/desk/chat/${enc(s.id)}`
    const when = s.updated_at ? ago(new Date(s.updated_at * 1000).toISOString()) : null
    const wait = s.waiting > 0 ? (s.waiting_kind === 'approval' ? '승인 대기' : '질문 대기') : ''
    return `<a class="nav-item nav-agent" href="${href}" title="${esc(folder)} 에서 일하는 에이전트 — 누르면 그 대화로">
      <span class="dot" style="--c:${wait ? 'var(--orange)' : hot ? 'var(--green)' : 'var(--orange)'}"></span>
      <span class="label"><span class="ellipsis">${esc(s.title || '대화')}</span><span class="nav-agent-meta ellipsis">${wait ? `<span class="warn">${wait}</span> · ` : ''}${esc(folder)}${when ? ` · ${esc(when)}` : ''}</span></span></a>`
  }).join('')
}
async function pollAgents() {
  try { agentSessions = (await get('/v1/sessions')).sessions || [] } catch { agentSessions = [] }
  agentsLoaded = true
  renderAgentNav()
}

// ---- 라우팅 -----------------------------------------------------------------

function route() {
  return location.hash || '#/home'
}

/* 화면을 읽는 동안의 표시 (변경)
 * 변경 전 정책: 읽는 화면(revenue·board·plan·desk·search·activity·usage·docs·settings)은 `main` 안을 '불러오는 중…' 글자로
 *   통째로 바꿨다. 그래서 활동 탭·제품 필터를 바꿀 때마다 먼저 보던 목록이 사라졌다 돌아와 화면이 튀었고 표 위치도 매번 달라졌다.
 * 변경 후 정책: 먼저 보던 화면은 그대로 두고 내용 영역 위에 스피너를 얹는다(`main.busy`, 사이드바는 계속 누를 수 있다).
 *   0.15초 안에 끝나면 스피너를 보이지 않는다 — 빠른 전환에서 깜빡이지 않게.
 * 변경 이유: 읽는 동안 페이지를 비우지 않게 (소유자 2026-12-21).
 * 영향 범위: 라우팅 `render()` 의 읽는 화면. 채팅 화면(`main.full`)과 첫 열 때 `index.html` 자리 표시는 그대로다. */
let pageDone = null
function pageLoading(main) {
  pageDone?.() // 먼저 화면을 읽던 것이 남긴 스피너는 거둔다
  const timer = setTimeout(() => {
    main.classList.add('busy')
    main.setAttribute('aria-busy', 'true')
  }, 150)
  const done = () => {
    clearTimeout(timer)
    if (pageDone !== done) return // 이후 화면이 맡았다 — 스피너는 거기서 거둔다
    pageDone = null
    main.classList.remove('busy')
    main.removeAttribute('aria-busy')
  }
  pageDone = done
  return done
}

/* 화면 고르기 (변경)
 * 변경 전 정책: `#/advice` 는 제안 화면, 채팅은 `#/p/{제품}/chat` 하나로 그 폴더의 최근 대화를 열었다.
 * 변경 후 정책: `#/advice` 는 `#/desk`(보고함)로 바꿔 연다. `#/desk/{탭}` 은 보고함(열 때마다 다시 읽고, 처리 중이 있으면 5초마다).
 *   `#/p/{제품}/chat/{세션}` 은 그 제품 채팅에서 그 세션을, `#/desk/chat/{세션}` 은 제품 없는 제안의 대화를 연다 (연 뒤 주소에서 세션은 뺀다).
 * 변경 이유: 보고함에서 물어보기·대화 보기로 그 제안 세션을 바로 열게 (소유자 2026-11-13).
 * 영향 범위: 화면 주소. 다른 화면은 그대로. */
async function render() {
  if (/^#\/advice(\/|$)/.test(route())) history.replaceState(null, '', '#/desk')
  const r = route()
  releaseFileURLs() // 앞 화면의 에셋 미리보기 주소를 푼다
  document.body.classList.remove('nav-open')
  closeMenu()
  closeModal()
  pageDone?.() // 읽던 중 채팅 등 다른 화면으로 가면 스피너를 거둔다
  renderNav(r)
  const main = $('#main')
  const parts = r.slice(2).split('/').map(decodeURIComponent)
  // 제품 화면은 '현황 | 만드는 중 | 채팅' 중 마지막으로 본 쪽을 연다
  if (parts[0] === 'p' && parts[2]) wsMode.set(parts[1], parts[2] === 'chat' ? 'chat' : parts[2] === 'building' ? 'building' : 'overview')
  if (parts[0] === 'p' && (parts[2] === 'chat' || (!parts[2] && wsMode.get(parts[1]) === 'chat'))) {
    try { mountWorkspace(parts[1], parts[2] === 'chat' ? parts[3] : undefined) } catch (e) { toast(e.message || String(e), 'error') }
    return
  }
  if (parts[0] === 'desk' && parts[1] === 'chat') {
    try { mountDeskChat(parts[2]) } catch (e) { toast(e.message || String(e), 'error') }
    return
  }
  if (parts[0] === 'chat') {
    try { mountGlobalChat(parts[1]) } catch (e) { toast(e.message || String(e), 'error') }
    return
  }
  main.classList.remove('full')
  const done = pageLoading(main)
  try {
    switch (parts[0]) {
      case 'p': main.innerHTML = await productPage(parts[1], parts[2] || (wsMode.get(parts[1]) === 'building' ? 'building' : 'overview')); hydrateAssetThumbs(); break
      case 'revenue': main.innerHTML = await revenuePage(Number(parts[1]) || 30, parts[2] === 'sales' ? 'sales' : 'ads'); break
      case 'tasks': main.innerHTML = tasksPage(parts[1] || ''); break
      case 'board': await loadRuns(); main.innerHTML = boardPage(parts[1] || ''); scheduleBoardRefresh(); break
      case 'plan': main.innerHTML = parts[1] ? await planPage(parts[1]) : await planListPage(); scrollPlan(); hydrateAssetThumbs(); break
      case 'desk':
        if (state.desk) {
          main.innerHTML = deskPage(parts[1])
          refreshDeskPage()
          break
        }
        await loadDesk()
        renderNav(r)
        main.innerHTML = deskPage(parts[1])
        scheduleDeskPoll()
        break
      case 'inbox': main.innerHTML = await inboxPage(); break
      case 'search': main.innerHTML = await searchPage(parts[1] || ''); break
      case 'activity': main.innerHTML = await activityPage(parts[1], parts[2] || ''); break
      case 'usage': await loadUsage(); main.innerHTML = usagePage(); scheduleUsagePoll(); break
      case 'docs': main.innerHTML = parts[1] ? await docPage(parts[1]) : await docsPage(); hydrateAssetThumbs(); break
      case 'settings': main.innerHTML = await settingsPage(); { const f = $('form[data-act="prov-add"]'); if (f) syncPresetForm(f) } break
      default: main.innerHTML = homePage()
    }
  } catch (e) {
    main.innerHTML = `<div class="empty">화면을 그리지 못했습니다.</div>`
    toast(e.message || String(e), 'error')
  } finally {
    done()
  }
  window.scrollTo(0, 0)
}

// ---- 현황 -------------------------------------------------------------------

function refreshButton() {
  return state.refreshing
    ? `<button class="btn" disabled><span class="spin"></span>수집 중…</button>`
    : `<button class="btn" data-act="refresh">지금 수집</button>`
}

/* 현황 (변경)
 * 변경 전 정책: 'AI 제안' 카드(제안 4개·할 일로·숨기기), '자동 정리' 카드(기록·되돌리기·지금 정리), '내가 결정할 일' 카드가 따로 있었다.
 * 변경 후 정책: 셋을 '보고함' 요약 카드 하나로 — 결정할 것·처리 중·확인할 보고 수, 결정할 것 위 3개(보고함과 같은 카드 동작),
 *   '보고함 열기'. 자동 정리 기록·되돌리기·'지금 정리'는 보고함 화면에 있다. 승인·검토 줄·목록은 뺐다(플래너 인박스, 2026-11-20).
 * 변경 이유: 결정·보고를 보고함 한 곳에서 (소유자 2026-11-13).
 * 영향 범위: 현황 화면 가운데 카드들. 지표·아이디어·제품 카드는 그대로. */
function homePage() {
  const pf = state.portfolio
  if (!pf) return `<div class="loading">불러오는 중…</div>`
  const t = pf.totals || {}
  const when = ago(pf.collected_at)
  const ps = (pf.products || []).filter((p) => !p.archived)
  return `
  <div class="page-head">
    <div class="titles"><h1>현황</h1><div class="subtitle">${when ? `마지막 수집 ${esc(when)}` : '아직 수집하지 않았습니다'}${connectionNote(pf.connections)}</div></div>
    <button class="btn" data-act="new-product">새 제품</button>
    ${refreshButton()}
  </div>
  <form class="card quick-add" data-act="capture" style="padding:10px 16px;margin-bottom:12px"><input name="title" placeholder="떠오른 것 한 줄 — Enter 로 메모함에 담기" autocomplete="off"></form>
  <div class="kpis">
    ${kpi('7일 광고 수익', t.revenue_7d == null ? '—' : usd(t.revenue_7d), t.revenue_7d == null ? '<span class="muted">광고 수익 연결 안 됨</span>' : delta(t.revenue_7d, t.revenue_prev_7d))}
    ${(t.sales_7d || []).slice(0, 2).map((c) => kpi(`7일 판매 · ${esc(c.currency)}`, money(c.d7, c.currency), delta(c.d7, c.prev7))).join('')}
    ${kpi('미배포 제품', int(t.unreleased ?? 0), (t.unreleased || 0) > 0 ? '<span class="warn">사용자에게 아직 안 나감</span>' : '<span class="muted">모두 나갔습니다</span>')}
    ${kpi('진행 중', int(t.in_progress ?? 0), '<span class="muted">만드는 중 · 리뷰 · 출시 직전</span>')}
    ${kpi('결정 대기', int(deskDecideCount()), deskDecideCount() > 0 ? '<span class="warn">내 판단이 필요합니다</span>' : '<span class="muted">밀린 결정 없음</span>')}
  </div>
  ${deskSummaryCard()}
  ${ideasCard()}
  <div class="section">
    <div class="section-head"><h2>제품</h2><span class="muted small">${ps.length}개</span></div>
    ${ps.length ? `<div class="products">${ps.map(productCard).join('')}</div>` : `<div class="card empty">제품이 아직 없습니다. xita 데스크탑이나 xita 에게 새 제품을 만들어 달라고 하세요.</div>`}
  </div>`
}

function connectionNote(c) {
  if (!c) return ''
  const miss = []
  if (!c.play) miss.push('Play')
  if (!c.admob) miss.push('광고 수익')
  return miss.length ? ` · <a href="#/settings">${esc(miss.join('·'))} 연결 필요</a>` : ''
}

const kpi = (label, value, foot) => `<div class="kpi"><div class="kpi-label">${esc(label)}</div><div class="kpi-value">${value}</div><div class="kpi-foot">${foot || ''}</div></div>`

function versionLine(p) {
  const local = p.local?.version_name || (p.local?.version_code != null ? String(p.local.version_code) : null)
  let store = null
  if (p.store?.source === 'play') {
    const prod = p.store.tracks?.production
    store = prod != null ? `${prod}` : null
  } else if (p.store?.source === 'appstore') store = p.store.version
  const localCode = p.local?.version_code
  const localLabel = local ? (p.local?.version_name && localCode != null ? `${p.local.version_name} (${localCode})` : local) : '—'
  return `<div class="pver"><span>로컬 <b>${esc(localLabel)}</b></span><span>스토어 <b>${esc(store ?? '—')}</b></span></div>`
}

function productCard(p) {
  const work = p.work || {}
  const doing = (work.build || 0) + (work.review || 0) + (work.ship_ready || 0)
  const unrel = p.unreleased?.count || 0
  const rev = p.revenue
  const sale = p.sales
  /* 카드 배치 (변경, 2026-11-19)
   * 변경 전 정책: 미배포·진행 중·크래시 줄이 수익 줄 위에 있어 수익이 카드 아래쪽에 좁게 붙었다.
   * 변경 후 정책: 수익 줄(pfoot)이 카드 한 행 전체 너비를 쓰고, 미배포·진행 중·크래시는 카드 하단 우측으로 모은다.
   *   제품 운영 상태 색은 statusColor 가 맡는다(관리 모드 청록 추가).
   * 변경 이유: 현황 제품 카드 레이아웃 정리 (사용자 처리메모 3, 2026-11-19). xita 데스크탑 ProductTile 과 같은 배치.
   * 영향 범위: 현황 제품 카드 표시만. 값·계산·링크는 그대로. */
  return `
  <a class="card clickable pcard" href="#/p/${enc(p.id)}">
    <div class="pcard-top">
      <div class="ptype" title="${esc(typeLabelOf(p))}">${icon(typeIconOf(p), '')}</div>
      <div style="flex:1;min-width:0"><div class="pname ellipsis">${esc(p.name)}</div>
        <div class="row small muted" style="margin-top:2px">${chip(p.status)}${p.monetization ? `<span class="ellipsis">${esc(p.monetization)}</span>` : ''}</div></div>
    </div>
    ${versionLine(p)}
    <div class="pfoot">
      <div class="rev">${rev ? `<div class="small muted">7일 수익</div><div class="v">${usd(rev.d7)} <span class="small">${miniDelta(rev.d7, rev.prev7)}</span></div>`
        : sale ? `<div class="small muted">7일 판매</div><div class="v">${money(sale.d7, sale.currency)} <span class="small">${miniDelta(sale.d7, sale.prev7)}</span></div>`
        : `<div class="small faint">수익 기록 없음</div>`}</div>
      ${rev?.daily ? sparkline(rev.daily.slice(-14)) : sale?.daily ? sparkline(sale.daily.slice(-14)) : ''}
    </div>
    <div class="pcard-flags small">
      ${unrel ? `<span class="flag">● 미배포 ${unrel}건</span>` : '<span class="muted">미배포 없음</span>'}
      <span class="muted">진행 중 ${doing}</span>
      ${p.vitals?.crash_rate != null ? `<span class="${p.vitals.crash_rate >= 0.01 ? 'down' : 'muted'}">크래시 ${pct(p.vitals.crash_rate)}</span>` : ''}
    </div>
  </a>`
}

function miniDelta(cur, prev) {
  if (cur == null || prev == null || prev === 0) return ''
  const d = (cur - prev) / prev
  if (Math.abs(d) < 0.005) return ''
  return `<span class="${d > 0 ? 'up' : 'down'}">${d > 0 ? '▲' : '▼'}${Math.abs(d * 100).toFixed(0)}%</span>`
}

// ---- 보고함 -----------------------------------------------------------------

function analyzeButton(productId, label) {
  const key = productId || '*'
  if (state.analyzing === key) return `<button class="btn sm" disabled><span class="spin"></span>분석 중…</button>`
  return `<button class="btn sm" data-act="analyze" data-product="${esc(productId || '')}">${esc(label || (productId ? '이 제품 분석' : '다시 분석'))}</button>`
}

/* 보고함 (새 — 옛 '제안' 화면을 바꾼다)
 * 변경 전 정책: '제안' 화면은 제안 카드를 보이고 '할 일로 만들기·숨기기'만 했다. 왜 숨겼는지 남지 않았고, 제안을 AI 에게 묻거나
 *   맡길 수 없었다. 자동 정리 기록은 현황 카드에서 되돌리기만, 승인·검토는 현황 '내가 결정할 일'에 따로 있었다.
 * 변경 후 정책: 보고함(#/desk) 탭 넷.
 *   - 결정할 것: 제안 카드(맨 위 '승인·검토' 줄은 뺐다 — 플래너 인박스, 2026-11-20). 카드 동작 = 물어보기(제안 대화를 열고 그 채팅으로) ·
 *     즉시 처리(확인 뒤 AI 가 처리하고 보고) · 할 일로(그 할 일 링크) · 나중에(내일·1주·1달) · 삭제(이유 셋 + 메모, 다음 분석에 반영).
 *     숫자는 제안 수 (xita 데스크탑과 같은 정의).
 *   - 처리 중: 차례 기다림 / 처리 중(경과 시간·대화 보기·멈추기). 처리 중이 있으면 5초마다 다시 읽는다 (이 화면을 떠나면 멈춘다).
 *   - 확인할 보고(새것부터): 처리 보고(결과 한 줄·성공/실패·펼치면 전문, 확인·대화에서 이어가기·할 일로·다시 처리)와
 *     자동 정리 기록(대상 할 일로 이동·자세히·확인·되돌리기), 모두 확인.
 *   - 지난 것: 확인함·할 일로·삭제(이유)·나중에(날짜), 다시 꺼내기.
 *   동작은 미리 옮기지 않고 서버가 돌려준 카드로 바꾼 뒤 보고함을 다시 읽는다. 실패는 그 카드 안에 빨간 글로 보인다.
 *   아래 접힌 '감지된 신호'는 분석의 근거(옛 제안 화면의 목록)다. 키보드: 보고함에서 1~4 로 탭 이동 (입력 중이면 무시).
 * 변경 이유: 소유자가 AI 팀의 팀장으로 제안·보고를 받고 결정하게 — 표시만 하던 제안 카드가 너무 단순했다 (소유자 2026-11-13).
 *   xita 데스크탑 보고함과 같은 구성·문구다.
 * 영향 범위: `/v1/desk*`·자동 정리 되돌리기·분석 API 를 부른다. 현황 요약 카드·제품 개요 '이 제품 제안'·채팅 위 제안 막대도 같은 카드를 쓴다. */
/* 확인만 누르는 보고 없애기 (변경, 2026-12-22)
 * 변경 전 정책: 자동 정리 기록이 '확인할 보고'에 쌓여 정할 것이 없어도 확인을 눌러야 했고, 처리 결과도 모두 확인을 기다렸다.
 *   제안은 온 순서대로 전부 보였고, 즉시 처리는 로컬 커밋에서 멈췄다.
 * 변경 후 정책: '답할 보고'에는 실패했거나 소유자가 정할 것이 남은 처리만 온다. 자동 정리 기록은 '지난 것' 안에 확인 단추 없이 접어 둔다.
 *   결정할 것은 매출 효과순 몇 개만 보이고 나머지는 '다음 제안'에 접는다. 기대 효과·볼 지표를 보인다.
 *   '승인'은 커밋·푸시·스토어 문구 반영·앱 배포까지, '작업만 하고 배포 안 함'은 이 컴퓨터의 커밋까지 (이름·푸시 2026-12-23). 나간 제안의 앞뒤 수치는 '지난 것'의 성적표에.
 * 변경 이유: 의미 없는 확인을 없애고 성장 제안에 집중 (사용자 요청 2026-12-22). xita 데스크탑과 같은 구성·문구.
 * 영향 범위: 보고함 네 탭, 현황 요약, 제품 개요 '이 제품 제안', 채팅 위 제안 막대. */
const DESK_TABS = [['decide', '결정할 것'], ['working', '처리 중'], ['reports', '답할 보고'], ['past', '지난 것']]
const DESK_REASON = { unneeded: '필요 없음', already: '이미 함', wrong: '방향이 틀림' }
const AP_ICON = { move: 'tasks', new: 'plus', release: 'board', version: 'branch', research: 'search', review: 'check', idea: 'spark', triage: 'inbox', issues: 'clip', judge: 'brain' }

const deskLists = () => [...DESK_TABS.map(([k]) => k), 'backlog'].map((k) => [k, state.desk?.[k] || []])
/** 결정할 것 수 = 보고함 제안 (승인·검토 신호는 뺐다 — 플래너 인박스, 2026-11-20. xita 데스크탑과 같은 정의) */
const deskDecideCount = () => state.desk?.counts?.decide || 0
/** 보고함 제안 카드 (어느 탭이든) */
function deskCardOf(id) {
  for (const [, list] of deskLists()) {
    const c = list.find((x) => x.type === 'advice' && x.id === id)
    if (c) return c
  }
  return null
}
/** 카드가 든 탭 (목록에 없으면 상태로 짐작) */
function deskWhere(c) {
  for (const [k, list] of deskLists()) if (list.some((x) => x.type === 'advice' && x.id === c.id)) return k === 'backlog' ? 'decide' : k
  return { new: 'decide', discussing: 'decide', queued: 'working', processing: 'working', reported: 'reports' }[c.status] || 'past'
}

const dayStr = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`
/** '나중에' 날짜 (이 기기 날짜 기준): day 내일 · week 1주 뒤 · month 1달 뒤 */
function laterDay(kind) {
  const d = new Date()
  if (kind === 'month') d.setMonth(d.getMonth() + 1)
  else d.setDate(d.getDate() + (kind === 'week' ? 7 : 1))
  return dayStr(d)
}

/** 지난 시간 (처리 중 경과) */
function took(iso) {
  const t = Date.parse(iso || '')
  if (!Number.isFinite(t)) return ''
  const s = Math.max(0, Math.floor((Date.now() - t) / 1000))
  if (s < 60) return `${s}초`
  const m = Math.floor(s / 60)
  if (m < 60) return `${m}분 ${s % 60}초`
  return `${Math.floor(m / 60)}시간 ${m % 60}분`
}

/** 처리 보고의 결과 한 줄: '## 결과' 다음 줄 (같은 줄에 적었으면 그것), 없으면 첫 줄 */
function reportHead(text) {
  const lines = String(text || '').split('\n').map((l) => l.trim())
  const i = lines.findIndex((l) => /^#{1,6}\s*결과/.test(l))
  if (i >= 0) {
    const same = lines[i].replace(/^#{1,6}\s*결과\s*(\(한 줄\))?\s*[:：—-]?\s*/, '')
    if (same) return same
    for (const l of lines.slice(i + 1)) {
      if (!l) continue
      if (/^#{1,6}\s/.test(l)) break
      return l.replace(/^[-*+]\s+/, '')
    }
  }
  return (lines.find(Boolean) || '').replace(/^#{1,6}\s*/, '')
}

const deskProduct = (p) => (p ? `<a class="small muted" href="#/p/${enc(p)}">${esc(productName(p))}</a>` : '<span class="small faint">제품 없음</span>')

/** 승인·작업만 하기 확인 문구. ship = 푸시·스토어 반영·배포까지 */
function processNote(c, ship) {
  if (ship) return `${c?.product ? `${productName(c.product)}: ` : ''}AI 가 끝까지 실행합니다. 검증을 통과하면 커밋·푸시하고 스토어 문구 반영과 앱 프로덕션 배포(심사 제출)까지 합니다. 아직 푸시하지 않은 이전 커밋도 함께 올라갑니다. 가격 변경과 돈 쓰는 광고는 하지 않고 초안만 만들어 묻습니다.`
  return `AI 가 ${c?.product ? `${productName(c.product)} 저장소` : 'xita 기본 폴더'}에서 작업하고 보고합니다. 이 컴퓨터에 커밋까지만 하고 푸시·배포·스토어 반영은 하지 않습니다.`
}

/** 지난 것의 상태 문구 */
function pastLabel(c) {
  switch (c.status) {
    case 'done': return '끝남'
    case 'todo': return '할 일로'
    case 'deleted': return `삭제 (${DESK_REASON[c.reason] || c.reason || '이유 없음'})`
    case 'later': return `나중에 (${c.until || '—'})`
    default: return term(c.status)
  }
}

/** 펼친 상태를 기억하는 접기 (다시 그려도 그대로) */
const deskFold = (key, summary, body) =>
  `<details class="desk-fold" data-fold="${esc(key)}"${state.deskOpen.has(key) ? ' open' : ''}><summary>${summary}</summary>${body}</details>`

/** 제안 카드. where = 그 카드가 든 탭 (decide | working | reports | past) */
function deskCard(c, where = deskWhere(c)) {
  const [impLabel, impColor] = IMPACT[c.impact] || IMPACT.medium
  const dis = state.deskBusy.has(c.id) ? ' disabled' : ''
  const b = (act, label, cls = 'btn sm') => `<button type="button" class="${cls}" data-act="desk-${act}" data-id="${esc(c.id)}"${dis}>${label}</button>`
  const flags = []
  let body = ''
  let tools = ''
  let when = c.updated ? modified(c.updated) || '' : ''
  let whenIso = c.updated
  if (where === 'decide') {
    if (c.status === 'discussing') flags.push('<span class="chip" style="--c:var(--blue)">대화 중</span>')
    if (c.status === 'later') flags.push(`<span class="chip" style="--c:var(--orange)"${c.until ? ` title="${esc(c.until)} 로 미뤘던 제안"` : ''}>다시 올라옴</span>`)
    // 바로 완료 (2026-12-09): 처리·할 일 없이 결정할 것에서 지난 것으로 옮긴다 — 앱 DeskView decideActions 와 같다
    tools = b('ask', c.session ? '대화 열기' : '물어보기') + b('approve', '승인', 'btn primary sm') + b('process', '작업만 하고 배포 안 함') + b('todo', '할 일로')
      + b('done', '완료') + b('later', '나중에 ▾', 'btn ghost sm') + b('delete', '삭제', 'btn ghost sm danger')
  } else if (where === 'working') {
    body = c.status === 'processing'
      ? `<div class="desk-state"><span class="spin"></span>처리 중${c.updated ? ` · ${esc(took(c.updated))}` : ''}</div>`
      : '<div class="desk-state muted">차례 기다림</div>'
    tools = (c.session ? b('chat', '대화 보기') : '') + b('cancel', '멈추기', 'btn ghost sm danger')
  } else if (where === 'reports') {
    const r = c.report || {}
    if (r.at) { when = modified(r.at) || when; whenIso = r.at }
    if (c.pending) flags.push('<span class="chip" style="--c:var(--orange)">아직 안 나감</span>')
    body = `<div class="desk-result"><span class="chip" style="--c:${r.ok ? 'var(--green)' : 'var(--red)'}">${r.ok ? '성공' : '실패'}</span><span class="desk-result-line">${inlineMd(reportHead(r.text))}</span></div>
      ${r.text ? deskFold(`r:${c.id}`, '<span class="small">보고 전체</span>', `<div class="msg assistant desk-md">${renderMd(r.text, { preview: false })}</div>`) : ''}`
    tools = b('done', '확인', 'btn primary sm') + (r.session || c.session ? b('chat', '대화에서 이어가기') : '') + b('todo', '할 일로') + b('reprocess', '다시 처리', 'btn ghost sm')
  } else {
    /* 지난 것 대화 보기 (변경)
     * 변경 전 정책: 지난 것 카드에는 '할 일 열기/메모 열기'와 '다시 꺼내기'만 있었다.
     * 변경 후 정책: 카드에 연결된 세션(`c.report?.session || c.session`)이 있으면 '대화 보기' 버튼을 함께 표시한다.
     * 변경 이유: 지난 결정에서도 논의·처리했던 대화를 바로 다시 열어 볼 수 있게 개선.
     * 영향 범위: xita 웹 보고함 지난 것 탭(`deskCard`). */
    flags.push(`<span class="chip" style="--c:var(--gray)">${esc(pastLabel(c))}</span>`)
    if (c.status === 'deleted' && c.note) body = `<div class="small muted desk-note">메모 · ${esc(c.note)}</div>`
    const sid = c.report?.session || c.session
    tools = (sid ? b('chat', '대화 보기') : '')
      + (c.change ? `<button type="button" class="btn sm" data-act="desk-change" data-id="${esc(c.change)}" data-product="${esc(c.product || '')}">${deskIsMemo(c, c.change) ? '메모 열기' : '할 일 열기'}</button>` : '')
      + b('reopen', '다시 꺼내기', 'btn ghost sm')
  }
  /* 카드의 상세 내용 (변경, 2026-12-28)
   * 변경 전 정책: 근거가 있으면 늘 접기로 그렸다. 할 일이 없는 새 제품 제안은 접기 안이 비어, 눌러도 아무것도 나오지 않았다.
   * 변경 후 정책: 상세(`detail`)가 있으면 근거 아래 '상세 내용 보기'로 전문을 펼친다. 펼칠 내용이 없으면 근거를 그냥 글로 보인다.
   * 변경 이유: 새 제품 제안의 내용을 다 읽고 정하게 (사용자 요청 2026-12-28).
   * 영향 범위: xita 웹 보고함 카드. 할 일이 있는 제안의 접기는 그대로다. xita 데스크탑 DeskCardView 와 같은 내용. */
  const whyText = c.why ? `<span class="desk-why">${esc(c.why)}</span>` : ''
  const why = (c.action
    ? deskFold(`w:${c.id}`, whyText || '<span class="small muted">할 일 보기</span>',
      `<div class="desk-act" style="white-space:pre-wrap"><span class="muted">할 일 · </span>${esc(c.action)}</div>`)
    : whyText && `<div>${whyText}</div>`)
    + (c.detail ? deskFold(`d:${c.id}`, '<span class="small">상세 내용 보기</span>', `<div class="msg assistant desk-md">${renderMd(c.detail, { preview: false })}</div>`) : '')
  const gain = c.expected && where !== 'working'
    ? `<div class="small desk-gain"><span class="muted">기대 효과 · </span>${esc(c.expected)}${c.metric ? ` <span class="muted">(볼 지표: ${esc(c.metric)})</span>` : ''}</div>` : ''
  const panel = where !== 'working' && state.deskPanel === c.id ? deskDeletePanel(c) : ''
  const err = state.deskErr.get(c.id)
  return `<div class="desk-card" style="--c:${impColor}" data-card="${esc(c.id)}" data-status="${esc(c.status)}" data-ctx="desk" data-id="${esc(c.id)}">
    <div class="desk-top">
      ${c.kind ? `<span class="chip" style="--c:var(--accent)">${esc(ADVICE_KIND[c.kind] || c.kind)}</span>` : ''}
      <span class="chip" style="--c:${impColor}">${impLabel}</span>${flags.join('')}
      ${deskProduct(c.product)}<span class="spacer"></span>${when ? `<span class="small faint"${stamp(whenIso) ? ` title="마지막 수정 ${esc(stamp(whenIso))}"` : ''}>${esc(when)}</span>` : ''}
    </div>
    <div class="desk-title">${c.with?.length ? `${esc(productName(c.product))} 제안 ${int(c.with.length + 1)}건` : esc(c.title)}</div>
    ${c.with?.length ? deskWith(c) : `${why}${gain}`}${body}${panel}
    ${err ? `<div class="desk-err">${esc(err)}</div>` : ''}
    ${panel ? '' : `<div class="desk-tools">${tools}</div>`}
  </div>`
}

/** 할 일로 간 곳이 메모함 메모인가 (제품 없는 제안은 메모함으로 간다) */
const deskIsMemo = (c, change) => !item('changes', change) && (!!item('workbench', change) || !c?.product)

/** 삭제 패널: 이유 셋(필수) + 메모(선택) */
function deskDeletePanel(c) {
  const d = state.deskDraft || {}
  return `<form class="desk-del" data-act="desk-delete-go" data-id="${esc(c.id)}">
    <div class="small"><b>왜 지우나요?</b> <span class="muted">다음 제안에 반영됩니다.</span></div>
    <div class="desk-reasons">${Object.entries(DESK_REASON).map(([k, l]) => `<label><input type="radio" name="reason" value="${k}"${d.reason === k ? ' checked' : ''}> ${l}</label>`).join('')}</div>
    <input name="note" value="${esc(d.note || '')}" placeholder="메모 (선택) — 예: 광고는 당분간 손대지 않는다" autocomplete="off">
    <div class="row"><span class="spacer"></span><button type="button" class="btn ghost sm" data-act="desk-delete-cancel" data-id="${esc(c.id)}">취소</button>
      <button class="btn danger sm"${state.deskBusy.has(c.id) ? ' disabled' : ''}>삭제</button></div>
  </form>`
}

/** 자동 정리 기록 한 줄 (autopilot.jsonl 한 행) */
function deskRecord(r) {
  const k = `k:${r.key}`
  const dis = state.deskBusy.has(k) || state.deskBusy.has('*') ? ' disabled' : ''
  const name = r.name || r.target || ''
  const target = r.target
    ? `<button type="button" class="linkish" data-act="desk-change" data-id="${esc(r.target)}" data-product="${esc(r.product || '')}" title="이 할 일 열기">${esc(name)}</button>`
    : esc(name)
  const detail = [
    r.from || r.to ? `${r.from ? `${esc(term(r.from))} → ` : '→ '}${esc(term(r.to || ''))}` : '',
    r.reason ? esc(r.reason) : '',
  ].filter(Boolean)
  const err = state.deskErr.get(k)
  return `<div class="desk-rec" data-key="${esc(r.key)}" data-ctx="deskrec" data-id="${esc(r.key)}" data-op="${esc(r.op_id || '')}">
    <span class="desk-rec-icon" title="자동 정리">${icon(AP_ICON[r.kind] || 'activity', '')}</span>
    <div class="main">
      <div class="title">${esc(AP_KIND[r.kind] || r.kind || '자동 정리')} · ${target}</div>
      <div class="meta"${stamp(r.at) ? ` title="마지막 수정 ${esc(stamp(r.at))}"` : ''}>${r.product ? `${deskProduct(r.product)} · ` : ''}자동 정리 · ${esc(modified(r.at) || '')}</div>
      ${detail.length ? deskFold(k, '<span class="small">자세히</span>', `<div class="small desk-rec-detail">${detail.join(' · ')}</div>`) : ''}
      ${err ? `<div class="desk-err">${esc(err)}</div>` : ''}
    </div>
    <div class="desk-tools">${r.op_id ? `<button type="button" class="btn ghost sm" data-act="desk-undo" data-op="${esc(r.op_id)}" data-key="${esc(r.key)}"${dis}>되돌리기</button>` : ''}</div>
  </div>`
}

/** 내용 보고 한 줄 글: 무엇을 했는지만 */
function deskNoteText(r) {
  const name = r.name || r.target || ''
  const what = r.kind === 'move' ? `${name}: ${r.from ? `${term(r.from)} → ` : ''}${term(r.to || '')}`
    : r.kind === 'version' ? `${r.from ? `${r.from} → ` : ''}${r.to || ''}`
      : r.kind === 'release' ? `${name} 출시됨`
        : r.name || r.reason || name
  return `${r.product ? `${productName(r.product)} · ` : ''}${AP_KIND[r.kind] || '자동 정리'} — ${what}`
}

/* 내용 보고 묶음 (변경, 2026-12-22)
 * 변경 전 정책: 자동 정리 기록마다 아이콘·자세히·되돌리기·확인이 붙은 줄을 하나씩 보여, 하나하나 확인해야 했다.
 * 변경 후 정책: 기록을 한 카드에 글로만 모으고 '확인' 하나로 모두 닫는다. 되돌리기·대상 열기는 접힌 '자세히' 안에 둔다.
 *   실제 진행이 필요한 제안은 데몬이 '결정할 것' 카드로 올린다.
 * 변경 이유: 내용만 알리는 보고가 너무 많았다 (사용자 요청 2026-12-22). xita 데스크탑과 같은 구성·문구.
 * 영향 범위: 보고함 확인할 보고, 제품 개요 '이 제품 제안'.
 * (변경, 2026-12-22) 확인 단추를 없애고 '지난 것'의 접힌 칸으로 옮겼다. 14일이 지나면 저절로 빠진다. */
function deskNotes(records) {
  if (!records.length) return ''
  return `<div class="card section desk-notes">${deskFold('notes', `<b>자동으로 처리한 기록</b> <span class="small muted">${int(records.length)}건 · 확인하지 않아도 됩니다</span>`,
    `<ul>${records.map((r) => `<li>${esc(deskNoteText(r))}</li>`).join('')}</ul>
    ${deskFold('notes:detail', '<span class="small">자세히 · 되돌리기</span>', records.map(deskRecord).join(''))}`)}</div>`
}

const OUTCOME = { better: ['좋아짐', 'var(--green)'], worse: ['나빠짐', 'var(--red)'], same: ['차이 없음', 'var(--gray)'], unclear: ['판단하기엔 적음', 'var(--gray)'], measuring: ['재는 중', 'var(--blue)'] }
const MEASURE = { visitors: '스토어 방문', acquisitions: '스토어 설치', orders: '판매', ad_usd: '광고 수익' }

/** 나간 제안의 앞뒤 같은 기간 수치 */
function deskOutcomes(rows) {
  if (!rows.length) return ''
  const val = (o, k) => (k === 'ad_usd' ? usd(o?.[k] || 0) : int(o?.[k] || 0))
  return `<div class="card section desk-outcomes"><div class="card-head"><h3>제안 성적표</h3><span class="small muted">나간 날 앞뒤 같은 기간 비교 · 다른 요인이 섞일 수 있습니다</span></div>
    <div class="list">${rows.map((o) => {
      const [label, color] = OUTCOME[o.verdict] || OUTCOME.unclear
      const detail = o.before ? `${MEASURE[o.measure] || o.measure} ${val(o.before, o.measure)} → ${val(o.after, o.measure)} (${int(o.days)}일씩)` : `${int(o.days)}일째, 7일이 지나면 비교합니다`
      return `<div class="list-row"><span class="chip" style="--c:${color}">${label}</span><div class="main"><div class="title">${esc(o.title)}</div>
        <div class="meta">${esc(productName(o.product))} · ${esc(ADVICE_KIND[o.kind] || o.kind)} · ${esc(o.shipped)} 나감 · ${esc(detail)}</div></div></div>`
    }).join('')}</div></div>`
}

/** 답할 보고: 실패했거나 소유자가 정할 것이 남은 처리 */
const deskReports = (list) => list.map((c) => deskCard(c, 'reports')).join('')

/* 결정할 것을 앱별로 묶기 (새, 2026-12-23)
 * 변경 전 정책: 제안을 한 장씩 보여 하나씩 승인했다. 같은 앱의 제안 여럿을 승인하면 처리·배포·보고가 그만큼 따로였다.
 * 변경 후 정책: 같은 앱의 제안이 둘 이상이면 한데 모으고 머리에 '모두 승인'을 둔다. 처리·배포·보고는 앱마다 한 번이다.
 *   카드의 승인·나중에·삭제로 하나씩 정할 수도 있다.
 * 변경 이유: 여러 사항이면 묶어서 보고하고 한 번에 처리하게 (사용자 요청 2026-12-23). xita 데스크탑과 같은 구성·문구.
 * 영향 범위: 보고함 결정할 것·다음 제안의 순서와 묶음 머리.
 *
 * (변경, 2026-12-23) 앱마다 최종 보고 카드 하나
 * 변경 전 정책: 앱 머리 아래에 제안 카드가 낱장으로 이어졌고, 조사원마다의 제안을 직접 견줘야 했다.
 * 변경 후 정책: 정리 담당이 취합한 결론·설명과 효과순 항목을 카드 하나로 보인다. 항목의 체크를 빼고 승인하면 그 항목은
 *   폐기한다(2026-12-24, 전에는 30일 뒤 다시 올라왔다). 정리 담당이 뺀 것과 이유, 제안 원문은 접어 둔다. 최종 보고가 아직 없으면 항목만 묶어 보인다.
 * 변경 이유: 취합한 최종 보고 하나를 보고 정하게 (사용자 요청 2026-12-23). xita 데스크탑과 같은 구성·문구.
 * 영향 범위: 보고함 결정할 것·다음 보고, 현황 요약, 제품 개요 '이 제품 제안'. */
function deskDecideList(list) {
  const groups = new Map()
  for (const c of list) {
    const k = c.product || `-${c.id}`
    groups.set(k, [...(groups.get(k) || []), c])
  }
  return [...groups].map(([p, cards]) => (cards[0].product ? deskAppCard(p, cards) : cards.map((c) => deskCard(c, 'decide')).join(''))).join('')
}

/** 앱(제품 없는 제안은 한 장) 단위로 앞의 n 개까지 */
function deskFirst(list, n) {
  const keys = new Set()
  return list.filter((c) => {
    const k = c.product || `-${c.id}`
    if (!keys.has(k) && keys.size === n) return false
    keys.add(k)
    return true
  })
}

/** 앱 보고에서 이번에는 뺀 항목 id (다시 그려도 남는다) */
const deskOff = new Set()

/** 앱 하나의 최종 보고. 정리 담당의 보고가 아직 없으면 제안을 그대로 묶는다 */
function deskApp(p, cards) {
  const a = (state.desk?.apps || []).find((x) => x.product === p) || { items: cards.map((c) => ({ id: c.id })) }
  return { ...a, rows: a.items.map((it) => ({ ...it, c: cards.find((c) => c.id === it.id) })).filter((r) => r.c) }
}

function deskAppCard(p, cards) {
  const key = `p:${p}`
  const err = state.deskErr.get(key)
  const a = deskApp(p, cards)
  const n = a.rows.filter((r) => !deskOff.has(r.id)).length
  const b = (mode, label, cls, off) => `<button type="button" class="${cls}" data-act="desk-approve-all" data-product="${esc(p)}" data-mode="${mode}"${off || state.deskBusy.has(key) ? ' disabled' : ''}>${label}</button>`
  return `<div class="desk-app" data-app="${esc(p)}">
    <div class="desk-top">${deskProduct(p)}<span class="small muted">제안 ${int(a.rows.length)}건</span><span class="spacer"></span>${a.at ? `<span class="small faint">${esc(modified(a.at) || '')}</span>` : ''}</div>
    ${a.headline ? `<div class="desk-title">${esc(a.headline)}</div>` : ''}
    ${a.summary ? `<div class="desk-app-sum">${esc(a.summary)}</div>` : ''}
    ${a.rows.map((r, i) => `<label class="desk-app-item${deskOff.has(r.id) ? ' off' : ''}"><input type="checkbox" data-desk-pick="${esc(r.id)}"${deskOff.has(r.id) ? '' : ' checked'}>
      <span><b>${i + 1}. ${esc(r.c.title)}</b> <span class="chip" style="--c:var(--accent)">${esc(ADVICE_KIND[r.c.kind] || r.c.kind || '')}</span>
      ${r.note || r.c.why ? `<span class="small muted">${esc(r.note || r.c.why)}</span>` : ''}${r.also?.length ? `<span class="small faint">같은 제안 ${int(r.also.length)}건을 합쳤습니다</span>` : ''}</span></label>`).join('')}
    ${deskFold(`e:${p}`, '<span class="small">제안 원문 보기</span>', `<div class="desk-list">${cards.map((c) => deskCard(c, 'decide')).join('')}</div>`)}
    ${a.dropped?.length ? deskFold(`x:${p}`, `<span class="small">정리하며 뺀 제안 ${int(a.dropped.length)}건</span>`, `<ul class="small muted">${a.dropped.map((x) => `<li>${esc(x.title || x.id)} — ${esc(x.reason || '')}</li>`).join('')}</ul>`) : ''}
    ${err ? `<div class="desk-err">${esc(err)}</div>` : ''}
    <div class="desk-tools">${b('ship', `${int(n)}건 승인`, 'btn primary sm', !n)}${b('work', '작업만 하고 배포 안 함', 'btn sm', !n)}${b('later', '모두 나중에', 'btn ghost sm')}</div></div>`
}

/* mode: ship = 배포까지, work = 작업만, later = 모두 30일 뒤로.
 * (변경, 2026-12-24) 체크를 뺀 항목은 폐기
 * 변경 전 정책: 체크를 뺀 항목은 later 로 보내 30일 뒤 다시 올라왔다.
 * 변경 후 정책: 체크를 뺀 항목은 drop 으로 보내 폐기한다. '모두 나중에'만 later 로 미룬다.
 * 변경 이유: 고른 것만 처리하고 고르지 않은 것은 버린다 (사용자 요청 2026-12-24). 앱 DeskAppCard 와 같다.
 * 영향 범위: 보고함 앱 보고 카드의 승인·작업만 단추. */
async function deskApproveAll(p, mode) {
  const key = `p:${p}`
  if (state.deskBusy.has(key)) return
  const { rows } = deskApp(p, [...(state.desk?.decide || []), ...(state.desk?.backlog || [])].filter((c) => c.product === p))
  const flat = (list) => list.flatMap((r) => [r.id, ...(r.also || [])])
  const on = mode === 'later' ? [] : rows.filter((r) => !deskOff.has(r.id))
  const off = rows.filter((r) => !on.includes(r))
  const ids = flat(on)
  const later = mode === 'later' ? flat(off) : []
  const drop = mode === 'later' ? [] : flat(off)
  const skipped = off.length ? ` 체크를 뺀 ${off.length}건은 폐기합니다.` : ''
  if (mode === 'ship' && !confirm(`${productName(p)}: 제안 ${on.length}건을 한 번에 처리합니다. 검증을 통과하면 커밋·푸시하고 스토어 문구 반영과 앱 프로덕션 배포(심사 제출)를 한 번만 하고, 보고도 하나로 옵니다. 아직 푸시하지 않은 이전 커밋도 함께 올라갑니다. 가격 변경과 돈 쓰는 광고는 하지 않고 초안만 만들어 묻습니다.${skipped}`)) return
  if (mode === 'work' && !confirm(processNote({ product: p }, false) + skipped)) return
  state.deskBusy.add(key)
  state.deskErr.delete(key)
  paintDesk()
  try {
    await post('/v1/desk/approve', { ids, later, drop, ship: mode === 'ship' })
    rows.forEach((r) => deskOff.delete(r.id))
    await loadDesk().catch(() => {})
    if (on.length) toast(`제안 ${on.length}건을 한 번에 맡겼습니다`, 'ok', { href: '#/desk/working', label: '처리 중 보기' })
    else toast('30일 뒤 다시 올립니다', 'ok')
  } catch (e) {
    state.deskErr.set(key, e.message || String(e))
  } finally {
    state.deskBusy.delete(key)
    paintDesk()
  }
}

/** 함께 처리한 제안 목록. 전에 따로 받은 보고가 있으면 접어 둔다 */
function deskWith(c) {
  if (!c.with?.length) return ''
  return `<div class="small desk-with"><div>· ${esc(c.title)}</div>${c.with.map((w) => (w.report
    ? deskFold(`m:${w.id}`, `· ${esc(w.title || w.id)} <span class="muted">이전 보고</span>`, `<div class="msg assistant desk-md">${renderMd(w.report, { preview: false })}</div>`)
    : `<div>· ${esc(w.title || w.id)}</div>`)).join('')}</div>`
}

function deskDecide(d) {
  const list = d.decide || []
  const next = d.backlog || []
  const paused = d.paused ? `<div class="card small desk-paused"><b>자동 조사가 꺼져 있습니다.</b> <span class="muted">새 제안이 올라오지 않습니다.</span> <a href="#/settings">설정에서 켜기</a></div>` : ''
  return `${paused}<div class="card desk-list" data-desk-list="decide">${list.length ? deskDecideList(list)
      : '<div class="empty">지금 결정할 제안이 없습니다. ‘AI 분석’으로 새로 받을 수 있습니다.</div>'}</div>
    ${next.length ? `<div class="card section">${deskFold('backlog', `<b>다음 보고</b> <span class="small muted">${int(new Set(next.map((c) => c.product || c.id)).size)}개 · 위에서 정하면 차례로 올라옵니다</span>`, `<div class="desk-list">${deskDecideList(next)}</div>`)}</div>` : ''}`
}

function deskPage(tab) {
  const d = state.desk
  if (!d) return '<div class="loading">불러오는 중…</div>'
  if (!DESK_TABS.some(([k]) => k === tab)) tab = 'decide'
  const n = { ...(d.counts || {}), decide: deskDecideCount() }
  const a = d.analysis || {}
  const ap = state.autopilot
  const sub = [a.at ? `마지막 분석 ${ago(a.at) || ''}${a.source === 'rule' ? ' · 규칙으로 찾은 신호' : a.source ? ` · ${a.source}` : ''}` : '아직 분석하지 않았습니다']
  if (ap) sub.push(!ap.enabled ? '자동 정리 꺼짐' : ap.last ? `자동 정리 ${ago(ap.last)}` : '자동 정리 아직 돌지 않음')
  let body
  switch (tab) {
    case 'working': {
      const list = d.working || []
      body = `<div class="card desk-list" data-desk-list="working">${list.length ? list.map((c) => deskCard(c, 'working')).join('')
        : '<div class="empty">처리 중인 제안이 없습니다. 결정할 것에서 ‘승인’을 누르면 AI 가 맡아 끝까지 처리합니다.</div>'}</div>`
      break
    }
    case 'reports': {
      const list = d.reports || []
      body = `<div class="row desk-bar"><span class="muted small">실패했거나 직접 정할 것이 남은 처리만 옵니다. 문제없이 끝난 처리는 스스로 닫혀 ‘지난 것’으로 갑니다.</span><span class="spacer"></span>
          ${list.length ? `<button type="button" class="btn sm" data-act="desk-ack-all"${state.deskBusy.has('*') ? ' disabled' : ''}>모두 닫기</button>` : ''}</div>
        <div class="card desk-list" data-desk-list="reports">${list.length ? deskReports(list) : '<div class="empty">답할 보고가 없습니다.</div>'}</div>`
      break
    }
    case 'past': {
      const list = d.past || []
      body = `${deskOutcomes(d.outcomes || [])}<div class="card desk-list" data-desk-list="past">${list.length ? list.map((c) => deskCard(c, 'past')).join('') : '<div class="empty">지난 결정이 없습니다.</div>'}</div>
        ${deskNotes(d.log || [])}`
      break
    }
    default: body = deskDecide(d)
  }
  const sig = state.advice?.signals || []
  return `
  <div class="page-head">
    <div class="titles"><h1>보고함</h1><div class="subtitle">${esc(sub.join(' · '))}</div></div>
    ${ap?.running ? '<button class="btn sm" disabled><span class="spin"></span>정리 중…</button>'
      : `${tidyButton()}${ap ? '<button class="btn ghost sm" data-act="autopilot-run" title="출시·버전 맞추기·할 일 정리·조사를 지금 한 바퀴 돌립니다">지금 정리</button>' : ''}`}
    ${analyzeButton(null, 'AI 분석')}
  </div>
  ${a.errors?.length ? `<div class="card small desk-errs"><b>분석 중 문제</b><div class="muted">${a.errors.map(esc).join('<br>')}</div></div>` : ''}
  <div class="tabs desk-tabs">${DESK_TABS.map(([k, l]) => `<button class="${k === tab ? 'on' : ''}" data-go="#/desk/${k}" data-desk-tab="${k}">${l}${k === 'past' ? '' : ` <span class="desk-n">(${int(n[k] ?? 0)})</span>`}</button>`).join('')}</div>
  ${body}
  <details class="section desk-signals" data-fold="signals"${state.deskOpen.has('signals') ? ' open' : ''}>
    <summary><span class="desk-signals-title">감지된 신호</span><span class="muted small">${sig.length}개 · 분석의 근거</span></summary>
    <div class="card">${sig.length ? `<div class="list">${sig.map((s) => `
      <div class="list-row"><span class="dot" style="--c:${IMPACT[s.severity]?.[1] || 'var(--gray)'}"></span>
        <div class="main"><div class="title">${esc(s.title)}</div><div class="meta">${esc(s.detail || '')}</div></div>
        ${s.product ? `<a class="btn ghost sm" href="#/p/${enc(s.product)}">${esc(productName(s.product))}</a>` : ''}</div>`).join('')}</div>`
      : '<div class="empty">걸리는 신호가 없습니다.</div>'}</div>
  </details>`
}

/** 현황의 보고함 요약: 세 숫자 + 결정할 것 위 3개 (승인·검토 줄은 뺐다 — 플래너 인박스, 2026-11-20) */
function deskSummaryCard() {
  const d = state.desk
  const n = { ...(d?.counts || {}), decide: deskDecideCount() }
  const top = deskFirst(d?.decide || [], 3)
  return `<div class="card section desk-summary">
    <div class="card-head"><h3>보고함</h3>${analyzeButton(null, 'AI 분석')}<a class="btn ghost sm" href="#/desk">보고함 열기</a></div>
    <div class="desk-nums">${[['decide', '결정할 것'], ['working', '처리 중'], ['reports', '답할 보고']].map(([k, l]) =>
      `<a class="desk-num${k === 'decide' && n[k] ? ' hot' : ''}" href="#/desk/${k}" data-desk-num="${k}"><b>${int(n[k] ?? 0)}</b><span>${l}</span></a>`).join('')}</div>
    ${!d ? '<div class="empty">보고함을 불러오지 못했습니다.</div>'
      : top.length ? `<div class="desk-list">${deskDecideList(top)}</div>` : '<div class="empty">지금 결정할 제안이 없습니다.</div>'}
  </div>`
}

/** 제품 개요의 '이 제품 제안': 보고함 결정할 것·처리 중·확인할 보고 중 이 제품 것 */
function productDeskSection(id) {
  const d = state.desk || {}
  const mine = (x) => x.product === id
  const rows = [
    deskDecideList([...(d.decide || []), ...(d.backlog || [])].filter(mine)),
    ...(d.working || []).filter(mine).map((c) => deskCard(c, 'working')),
    deskReports((d.reports || []).filter(mine)),
  ].filter(Boolean)
  return `<div class="card section" id="desk-product"><div class="card-head"><h3>이 제품 제안</h3><a class="btn ghost sm" href="#/desk">보고함</a>${analyzeButton(id)}</div>
    ${rows.length ? `<div class="desk-list">${rows.join('')}</div>` : '<div class="empty">이 제품에 결정할 제안·보고가 없습니다. ‘이 제품 분석’으로 새로 받을 수 있습니다.</div>'}</div>`
}

/** 채팅 위 제안 막대 (Workspace.renderDeskBar) */
function deskBarHtml(c) {
  const where = deskWhere(c)
  const dis = state.deskBusy.has(c.id) ? ' disabled' : ''
  const b = (act, label, cls = 'btn sm') => `<button type="button" class="${cls}" data-act="desk-${act}" data-id="${esc(c.id)}"${dis}>${label}</button>`
  let tag = ''
  let tools = ''
  if (where === 'decide') tools = b('approve', '승인', 'btn primary sm') + b('process', '작업만 하고 배포 안 함') + b('todo', '할 일로') + b('delete-menu', '삭제 ▾', 'btn ghost sm danger')
  else if (where === 'working') {
    tag = c.status === 'processing' ? '<span class="chip" style="--c:var(--blue)">처리 중</span>' : '<span class="chip" style="--c:var(--gray)">차례 기다림</span>'
    tools = b('cancel', '멈추기', 'btn ghost sm danger')
  } else if (where === 'reports') {
    tag = `<span class="chip" style="--c:${c.report?.ok ? 'var(--green)' : 'var(--red)'}">보고 · ${c.report?.ok ? '성공' : '실패'}</span>`
    tools = b('done', '확인', 'btn primary sm') + b('todo', '할 일로') + b('reprocess', '다시 처리', 'btn ghost sm')
  } else {
    tag = `<span class="chip" style="--c:var(--gray)">${esc(pastLabel(c))}</span>`
    tools = b('reopen', '다시 꺼내기', 'btn ghost sm')
  }
  const err = state.deskErr.get(c.id)
  return `<span class="ws-desk-title">${icon('desk', '')}<span class="ellipsis" title="${esc(c.title)}">제안: ${esc(c.title)}</span></span>${tag}
    <span class="spacer"></span><span class="ws-desk-tools">${tools}<a class="btn ghost sm" href="#/desk">보고함으로</a></span>
    ${err ? `<div class="ws-desk-err">${esc(err)}</div>` : ''}`
}

/** 보고함이 보이는 곳을 다시 그린다 (스크롤은 그대로): 보고함·현황·제품 개요 칸·채팅 위 막대·사이드바 배지 */
function paintDesk() {
  const r = route()
  renderNav(r)
  const parts = r.slice(2).split('/').map(decodeURIComponent)
  const main = $('#main')
  if (parts[0] === 'desk' && parts[1] !== 'chat') main.innerHTML = deskPage(parts[1])
  else if (!parts[0] || parts[0] === 'home') main.innerHTML = homePage()
  else if (parts[0] === 'p') {
    const sec = document.getElementById('desk-product')
    if (sec) sec.outerHTML = productDeskSection(parts[1])
  }
  for (const w of [...workspaces.values(), deskChat, globalChat]) if (w?.el.isConnected) w.renderDeskBar()
}

/** 서버가 돌려준 카드로 바꿔 넣는다 (다시 읽기 전에 보이는 것) */
function deskPut(card) {
  if (!card || !state.desk) return
  for (const [, list] of deskLists()) {
    const i = list.findIndex((x) => x.type === 'advice' && x.id === card.id)
    if (i >= 0) list[i] = card
  }
}

/** 제안 하나에 동작을 보낸다. 성공하면 응답 카드로 바꾸고 보고함을 다시 읽는다. 실패는 카드 안 빨간 글 (null 을 돌려준다) */
async function deskAct(id, action, extra = {}) {
  if (state.deskBusy.has(id)) return null
  state.deskBusy.add(id)
  state.deskErr.delete(id)
  paintDesk()
  try {
    const r = await post(`/v1/desk/advice/${enc(id)}`, { action, ...extra })
    deskPut(r.card)
    // 할 일로 만들었으면 할 일 목록도 다시 읽는다 (그 할 일을 바로 열 수 있게)
    await Promise.all([loadDesk(), action === 'todo' ? loadWorkspace() : null].map((p) => p?.catch(() => {})))
    return r
  } catch (e) {
    state.deskErr.set(id, e.message || String(e))
    return null
  } finally {
    state.deskBusy.delete(id)
    paintDesk()
    scheduleDeskPoll()
  }
}

/** 기록 확인 (keys 또는 all). 응답이 보고함 전체라 그대로 쓴다 */
async function deskAck(body, busyKey) {
  state.deskBusy.add(busyKey)
  state.deskErr.delete(busyKey)
  paintDesk()
  try {
    state.desk = await post('/v1/desk/ack', body)
    return true
  } catch (e) {
    if (busyKey === '*') toast(e.message || String(e), 'error')
    else state.deskErr.set(busyKey, e.message || String(e))
    return false
  } finally {
    state.deskBusy.delete(busyKey)
    paintDesk()
  }
}

/* 자동 정리 기록 삭제 (새, 2026-11-20)
 * 변경 전 정책: 기록은 확인(닫기)으로 목록에서 숨기기만 했고, 감시 로그에는 그대로 남았다.
 * 변경 후 정책: 우클릭 '삭제…'가 감시 로그에서 그 기록을 영구히 지운다(/v1/desk/record/delete).
 *   저널은 그대로라 그 작업의 되돌리기(xita_undo)는 계속 된다.
 * 변경 이유: 보고함 기록도 제대로 삭제하고 싶다는 요청 (사용자 처리메모 4, 2026-11-20). 앱과 같은 API·같은 문구.
 * 영향 범위: 그 기록 하나. 확인을 받고, 응답이 보고함 전체라 그대로 쓴다. */
async function deskDeleteRecord(key) {
  if (!confirm('이 자동 정리 기록을 삭제할까요? 기록이 목록에서 영구히 사라집니다. 그 작업의 되돌리기는 계속 할 수 있습니다.')) return
  const busyKey = `k:${key}`
  state.deskBusy.add(busyKey)
  state.deskErr.delete(busyKey)
  paintDesk()
  try {
    state.desk = await post('/v1/desk/record/delete', { key })
    toast('기록을 삭제했습니다', 'ok')
  } catch (e) {
    state.deskErr.set(busyKey, e.message || String(e))
  } finally {
    state.deskBusy.delete(busyKey)
    paintDesk()
  }
}

async function deskProcess(id, ship = false) {
  if (!confirm(processNote(deskCardOf(id), ship))) return
  const r = await deskAct(id, 'process', { ship })
  if (r) toast('처리를 맡겼습니다 — 정할 것이 있을 때만 답할 보고에 올라옵니다', 'ok', { href: '#/desk/working', label: '처리 중 보기' })
}

/** 제안 세션의 채팅으로: 제품이 있으면 그 제품 채팅, 없으면 보고함 대화 */
function openDeskChat(c, sid) {
  const p = c?.product
  const known = p && ((state.portfolio?.products || []).some((x) => x.id === p) || item('products', p))
  location.hash = known ? `#/p/${enc(p)}/chat/${enc(sid)}` : `#/desk/chat/${enc(sid)}`
}

/** '할 일로' 결과 알림 — 링크를 누르면 그 할 일(제품 없으면 메모)을 연다 */
function toastTodo(c, change) {
  const memo = deskIsMemo(c, change)
  toast(memo ? `'${c?.title || ''}' 를 메모함에 담았습니다` : `'${c?.title || ''}' 를 ${productName(c.product)} 할 일로 만들었습니다`, 'ok',
    { href: memo ? '#/inbox' : `#/tasks/${enc(c.product)}`, label: memo ? '메모 열기' : '할 일 열기' })
  const a = $('#toasts').lastElementChild?.querySelector('a')
  if (a && change) Object.assign(a.dataset, { act: 'desk-change', id: change, product: c?.product || '' })
}

/** 처리 중이 있으면 5초마다 다시 읽는다 (보고함 화면에서만, 입력·메뉴·삭제 패널·보내는 중이면 그리기는 미룬다) */
let deskTimer = null
const onDeskPage = () => /^#\/desk(\/(decide|working|reports|past))?$/.test(route())
/** 지금 보고함을 다시 그려도 되나 (입력·메뉴·창·삭제 패널·보내는 중이면 미룬다) */
function deskQuiet() {
  const a = document.activeElement
  const typing = a && ['INPUT', 'TEXTAREA', 'SELECT'].includes(a.tagName) && $('#main').contains(a)
  return !typing && !document.getElementById('popmenu') && !document.getElementById('modal') && state.deskPanel == null && !state.deskBusy.size
}
/** 받아 둔 보고함을 보인 채 뒤에서 다시 읽고, 달라졌을 때만 다시 그린다 */
async function refreshDeskPage() {
  const before = JSON.stringify(state.desk)
  await loadDesk().catch((e) => toast(e.message || String(e), 'error'))
  if (!onDeskPage()) return
  if (JSON.stringify(state.desk) !== before) {
    if (deskQuiet()) paintDesk()
    else renderNav(route())
  }
  scheduleDeskPoll()
}
function scheduleDeskPoll() {
  clearTimeout(deskTimer)
  deskTimer = null
  if (!state.desk?.working?.length || !onDeskPage()) return
  deskTimer = setTimeout(async () => {
    deskTimer = null
    if (!onDeskPage()) return
    if (!document.hidden) {
      await loadDesk().catch(() => {})
      if (!onDeskPage()) return
      if (deskQuiet()) paintDesk()
      else renderNav(route())
    }
    scheduleDeskPoll()
  }, 5000)
}

// 펼친 접기를 기억한다 (toggle 은 거품이 없어 capture 로 받는다)
document.addEventListener('toggle', (ev) => {
  const d = ev.target
  if (!d.matches?.('details[data-fold]')) return
  if (d.open) state.deskOpen.add(d.dataset.fold)
  else state.deskOpen.delete(d.dataset.fold)
}, true)

// 삭제 패널에 고른 이유·메모를 기억한다 (다시 그려도 그대로)
document.addEventListener('input', (ev) => {
  const f = ev.target.closest?.('form.desk-del')
  if (f) state.deskDraft = { reason: f.querySelector('input[name="reason"]:checked')?.value || '', note: f.note?.value || '' }
})

// 보고함 단축키: 1~4 탭 (입력칸·메뉴·창이 떠 있거나 조합 중·보조키면 무시)
document.addEventListener('keydown', (ev) => {
  if (!onDeskPage() || ev.metaKey || ev.ctrlKey || ev.altKey || ev.isComposing) return
  const a = document.activeElement
  if (a && (['INPUT', 'TEXTAREA', 'SELECT'].includes(a.tagName) || a.isContentEditable)) return
  if (document.getElementById('popmenu') || document.getElementById('modal')) return
  const i = ['1', '2', '3', '4'].indexOf(ev.key)
  if (i < 0) return
  ev.preventDefault()
  location.hash = `#/desk/${DESK_TABS[i][0]}`
})

// ---- 제품 상세 --------------------------------------------------------------

const PRODUCT_TABS = [['overview', '개요'], ['work', '작업'], ['releases', '출시'], ['deploy', '배포'], ['listing', '등록정보'], ['marketing', '마케팅'], ['records', '기록'], ['info', '정보']]

/* 제품 화면 상단 전환 (변경, 2026-11-17)
 * 변경 전 정책: 상단은 '현황 | 채팅' 둘뿐이고 '만드는 중'은 하위 탭(개요·만드는 중·작업…)의 하나였다.
 * 변경 후 정책: 상단은 '현황 | 만드는 중 | 채팅' — xita 데스크탑 툴바와 같다. 제품 현황 머리와 채팅 머리가 이 함수를 같이 쓴다.
 *   '만드는 중'은 하위 탭에서 빼고, 만드는 중을 보고 있을 때는 하위 탭 줄을 숨긴다(데스크탑처럼 그 화면만).
 * 변경 이유: 웹에는 현황과 채팅 사이에 만드는 중 탭이 없었다 (소유자 2026-11-17).
 * 영향 범위: 제품 화면 머리·채팅 머리 전환과 하위 탭 구성. 주소(#/p/{id}/building)와 내용은 그대로. */
const modeSwitch = (id, mode) => `<div class="segmented" title="현황 · 만드는 중(작업 터미널) · 채팅 전환">${[['overview', '현황'], ['building', '만드는 중'], ['chat', '채팅']]
  .map(([k, l]) => `<button class="${k === mode ? 'on' : ''}"${k === mode ? '' : ` data-go="#/p/${enc(id)}/${k}"`}>${l}</button>`).join('')}</div>`

async function productPage(id, tab) {
  let p = (state.portfolio?.products || []).find((x) => x.id === id)
  let it = item('products', id)
  // 기획 확정 직후·에이전트 생성 중엔 아직 목록에 없을 수 있다 — 한 번 새로 읽고 다시 찾는다
  if (!p && !it) {
    await loadPortfolio().catch(() => {})
    await loadWorkspace().catch(() => {})
    p = (state.portfolio?.products || []).find((x) => x.id === id)
    it = item('products', id)
  }
  if (!p && !it) return `<div class="empty">제품을 불러오는 중… 방금 만든 제품이라면 잠시 후 나타납니다. <a href="#/home">현황으로</a></div>`
  const name = p?.name || it.name
  const head = `
  <div class="page-head center">
    <div class="ptype" style="width:48px;height:48px;border-radius:12px">${icon(typeIconOf(p), '')}</div>
    <div class="titles"><h1>${esc(name)}</h1>
      <div class="row wrap subtitle" style="gap:8px">${chip(p?.status || it?.status)}<span>${esc(typeLabelOf(p))}</span>${p?.monetization ? `<span>· ${esc(p.monetization)}</span>` : ''}${p?.package || p?.bundle_id ? `<span class="faint">· ${esc(p.package || p.bundle_id)}</span>` : ''}</div></div>
    ${modeSwitch(id, tab === 'building' ? 'building' : 'overview')}
    ${analyzeButton(id)}
  </div>
  ${tab === 'building' ? '' : `<div class="tabs">${PRODUCT_TABS.map(([k, l]) => `<button class="${k === tab ? 'on' : ''}" data-go="#/p/${enc(id)}/${k}">${l}</button>`).join('')}</div>`}`
  let body = ''
  switch (tab) {
    case 'work': body = await workTab(id); break
    case 'building': body = await buildingTab(id); break
    case 'releases': body = await releasesTab(id, p); break
    case 'deploy': body = await deployTab(id); break
    case 'listing': body = await listingTab(id); break
    case 'marketing': body = await marketingTab(id); break
    case 'records': body = await recordsTab(id); break
    case 'info': body = await infoTab(id, p); break
    default: body = overviewTab(id, p)
  }
  return head + body
}

function overviewTab(id, p) {
  if (!p) return `<div class="empty">아직 수집한 정보가 없습니다.</div>`
  const u = p.unreleased
  const tracks = p.store?.tracks ? Object.entries(p.store.tracks).sort((a, b) => trackRank(a[0]) - trackRank(b[0])) : []
  const rev = p.revenue
  const sale = p.sales
  const v = p.vitals
  const rv = p.reviews
  const doing = p.work?.doing || []
  return `
  <div class="grid-3">
    <div class="card"><div class="card-head"><h3>버전</h3></div>
      <dl class="kv">
        <dt>로컬</dt><dd>${esc(p.local?.version_name || '—')}${p.local?.version_code != null ? ` <span class="muted">(${p.local.version_code})</span>` : ''}</dd>
        ${tracks.map(([k, c]) => `<dt>${esc(trackLabel(k))}</dt><dd>${esc(c)}</dd>`).join('')}
        ${p.store?.source === 'appstore' ? `<dt>App Store</dt><dd>${esc(p.store.version || '—')}</dd>` : ''}
        ${p.local?.branch ? `<dt>브랜치</dt><dd>${esc(p.local.branch)}${p.local.dirty ? ` <span class="warn">· 커밋 안 한 파일 ${p.local.dirty}</span>` : ''}</dd>` : ''}
      </dl>
      ${p.store?.error ? `<div class="small down" style="margin-top:10px">스토어 조회 실패 · ${esc(p.store.error)}</div>` : ''}
      ${p.store?.checked_at ? `<div class="small faint" style="margin-top:10px">스토어 확인 ${esc(ago(p.store.checked_at))}</div>` : ''}
    </div>
    <div class="card"><div class="card-head"><h3>7일 수익</h3></div>
      ${rev ? `<div class="kpi-value">${usd(rev.d7)}</div><div class="kpi-foot">${delta(rev.d7, rev.prev7)}</div>
        <div class="small muted" style="margin-top:8px">광고 · 30일 ${usd(rev.d30)} · 노출 ${int(rev.impressions7)}</div>` : ''}
      ${sale ? `<div style="${rev ? 'margin-top:14px;padding-top:14px;border-top:1px solid var(--border)' : ''}"><div class="kpi-value">${money(sale.d7, sale.currency)}</div><div class="kpi-foot">${delta(sale.d7, sale.prev7)}</div>
        <div class="small muted" style="margin-top:8px">판매 · 30일 ${money(sale.d30, sale.currency)} · 주문 ${int(sale.orders30)}</div></div>` : ''}
      ${!rev && !sale ? '<div class="empty">광고·판매 수익 기록이 없습니다.</div>' : ''}
    </div>
    <div class="card"><div class="card-head"><h3>품질</h3></div>
      ${v && !v.error && v.crash_rate == null && v.anr_rate == null && v.note ? `<div class="empty">${esc(v.note)}</div>`
        : v && !v.error ? `<dl class="kv">
        <dt>크래시율</dt><dd class="${v.crash_rate >= 0.01 ? 'down' : ''}">${pct(v.crash_rate)}</dd>
        <dt>ANR율</dt><dd class="${v.anr_rate >= 0.0047 ? 'down' : ''}">${pct(v.anr_rate)}</dd>
        <dt>사용자</dt><dd>${int(v.users)}</dd></dl>
        <div class="small faint" style="margin-top:10px">최근 28일 · ${esc(ago(v.checked_at) || '')}</div>`
        : `<div class="empty">${v?.error ? `가져오지 못했습니다 · ${esc(v.error)}` : '품질 지표가 없습니다.'}</div>`}
    </div>
  </div>
  ${componentsSection(p)}
  ${rev?.daily ? `<div class="card section"><div class="card-head"><h3>최근 30일 수익</h3><a class="btn ghost sm" href="#/revenue">전체 수익</a></div>
    ${barChart(lastDates(rev.daily.length).map((d, i) => ({ date: d, value: rev.daily[i] || 0 })), { height: 160 })}</div>` : ''}
  ${sale?.daily ? `<div class="card section"><div class="card-head"><h3>최근 30일 판매 · ${esc(sale.currency)}</h3><a class="btn ghost sm" href="#/revenue/30/sales">전체 판매</a></div>
    ${barChart(lastDates(sale.daily.length).map((d, i) => ({ date: d, value: sale.daily[i] || 0 })), { height: 160, fmt: (v) => money(v, sale.currency) })}</div>` : ''}
  <div class="grid-2 section">
    <div class="card"><div class="card-head"><h3>미배포 변경</h3>${u?.count ? `<span class="chip" style="--c:var(--orange)">${u.count}건</span>` : ''}</div>
      ${u ? `<div class="small muted" style="margin-bottom:8px">${unreleasedBasis(u)}</div>
        ${u.ready_changes?.length ? `<div class="stack" style="margin-bottom:12px">${u.ready_changes.map((c) => `<div class="row">${chip(c.status)}<span class="ellipsis">${esc(c.name)}</span></div>`).join('')}</div>` : ''}
        ${u.commits?.length ? u.commits.slice(0, 10).map((c) => `<div class="commit"><code>${esc(c.hash)}</code><span class="ellipsis" style="flex:1">${esc(c.title)}</span><span class="faint small">${esc(String(c.date || '').slice(5))}</span></div>`).join('') : '<div class="empty">나가지 않은 커밋이 없습니다.</div>'}
        ${u.count > 10 ? `<div class="small faint" style="margin-top:6px">외 ${u.count - 10}건</div>` : ''}`
        : '<div class="empty">연결된 저장소가 없어 알 수 없습니다.</div>'}
    </div>
    <div class="card"><div class="card-head"><h3>진행 중</h3><a class="btn ghost sm" href="#/p/${enc(id)}/work">작업 보기</a></div>
      ${p.milestone ? `<div style="margin-bottom:12px"><div class="row"><b class="ellipsis" style="flex:1">${esc(p.milestone.name)}</b><span class="small ${p.milestone.overdue ? 'down' : 'muted'}">${p.milestone.target_date ? esc(p.milestone.target_date) + (p.milestone.overdue ? ' 지남' : '까지') : ''}</span></div>
        ${progressBar(p.milestone.progress, p.milestone.overdue)}</div>` : ''}
      ${doing.length ? `<div class="stack">${doing.map((n) => `<div class="row"><span class="dot" style="--c:var(--blue)"></span><span class="ellipsis">${esc(n)}</span></div>`).join('')}</div>` : '<div class="empty">진행 중인 할 일이 없습니다.</div>'}
    </div>
  </div>
  ${githubCard(p) || linearCard(p) ? `<div class="grid-2 section">${githubCard(p)}${linearCard(p)}</div>` : ''}
  ${v?.issues?.length ? `<div class="card section"><div class="card-head"><h3>주요 오류</h3></div>
    <table><thead><tr><th>원인</th><th>위치</th><th class="num">보고</th><th class="num">사용자</th></tr></thead><tbody>
    ${v.issues.map((i) => `<tr><td>${esc(i.cause)}</td><td class="muted">${esc(i.location || '')}</td><td class="num">${int(i.reports)}</td><td class="num">${int(i.users)}</td></tr>`).join('')}
    </tbody></table></div>` : ''}
  ${rv && (rv.recent?.length || rv.error) ? `<div class="card section"><div class="card-head"><h3>최근 리뷰</h3>${rv.avg_recent != null ? `<span class="muted small">평균 ★ ${rv.avg_recent.toFixed(1)}</span>` : ''}</div>
    ${rv.error ? `<div class="empty">가져오지 못했습니다 · ${esc(rv.error)}</div>` : rv.recent.map((r) => `<div class="review"><div class="row"><span class="stars">${'★'.repeat(r.stars || 0)}${'☆'.repeat(5 - (r.stars || 0))}</span><span class="faint small">${esc(r.date || '')}</span></div><div style="margin-top:4px">${esc(r.text)}</div></div>`).join('')}</div>` : ''}
  ${productDeskSection(id)}`
}

/* 구성 (모노레포·여러 저장소 제품) — 구성마다 종류·버전·미배포. 첫 번째가 대표(위 지표의 기준) */
function componentsSection(p) {
  if (!isMulti(p)) return ''
  const card = (c, i) => {
    const u = c.unreleased
    const n = u?.count || 0
    const localV = c.local?.version_name || (c.local?.version_code != null ? String(c.local.version_code) : '')
    const storeV = c.store?.tracks?.production ?? c.store?.version
    const commits = (u?.commits || []).slice(0, 8)
    return `<div class="card comp">
      <div class="pcard-top">
        <div class="ptype" title="${esc(appTypeLabel(c.app_type))}">${icon(c.app_type || 'OTHER', '')}</div>
        <div style="flex:1;min-width:0"><div class="pname ellipsis">${esc(c.name)}</div>
          <div class="small muted ellipsis">${esc(appTypeLabel(c.app_type))}${c.package || c.bundle_id ? ` · ${esc(c.package || c.bundle_id)}` : ''}</div></div>
        ${i === 0 ? '<span class="chip" style="--c:var(--accent)">대표</span>' : ''}
      </div>
      <div class="pver"><span>로컬 <b>${esc(localV || '—')}</b></span><span>스토어 <b>${esc(storeV ?? '—')}</b></span></div>
      ${n ? `<details class="comp-commits"><summary><span class="flag">● 미배포 커밋 ${n}개</span></summary>
          ${commits.map((cm) => `<div class="commit"><code>${esc(cm.hash)}</code><span class="ellipsis" style="flex:1">${esc(cm.title)}</span><span class="faint small">${esc(String(cm.date || '').slice(5))}</span></div>`).join('')}
          ${n > commits.length ? `<div class="small faint" style="margin-top:6px">외 ${n - commits.length}건</div>` : ''}
        </details>` : '<div class="small muted">내보낼 변경 없음</div>'}
    </div>`
  }
  return `<div class="section"><div class="section-head"><h2>구성</h2><span class="muted small">${p.components.length}개 · 한 제품을 이루는 앱·웹·CLI</span></div>
    <div class="grid-3">${p.components.map(card).join('')}</div></div>`
}

const trackRank = (t) => ({ production: 0, beta: 1, alpha: 2, internal: 3 }[t] ?? 4)
const trackLabel = (t) => ({ production: '프로덕션', beta: '베타', alpha: '알파', internal: '내부 테스트' }[t] || t)

function unreleasedBasis(u) {
  switch (u.basis) {
    case 'version_code': return `프로덕션 빌드(${esc(u.since)}) 이후${u.builds_ahead != null ? ` · ${u.builds_ahead}빌드 앞섬` : ''}`
    case 'release': return `마지막 출시(${esc(u.since)}) 이후`
    case 'tag': return `마지막 태그(${esc(u.since)}) 이후`
    case 'commit': return `스토어 버전을 만든 커밋(${esc(u.since)}) 이후`
    default: return '기준이 될 출시 기록이 없습니다'
  }
}

const progressBar = (v, bad) => `<div style="height:6px;border-radius:3px;background:var(--surface-2);margin-top:8px;overflow:hidden"><div style="height:100%;width:${Math.max(0, Math.min(100, v || 0))}%;background:${bad ? 'var(--red)' : 'var(--accent)'};border-radius:3px"></div></div>`

// ---- 작업 -------------------------------------------------------------------

async function workTab(id) {
  const cs = byType('changes').filter((c) => c.product === id && ownerTask(c))
  const msCard = await milestonesCard(id)
  const col = (title, list, add) => `
    <div class="col"><div class="col-head">${esc(title)}<span class="count">${list.length}</span></div>
      ${list.map(taskCard).join('') || '<div class="empty" style="padding:4px 4px 12px">비어 있습니다</div>'}
      ${add ? `<form class="quick-add" data-act="quick-add" data-product="${esc(id)}" data-status="${add}"><input name="title" placeholder="할 일 추가 — Enter" autocomplete="off"></form>` : ''}
    </div>`
  const doing = cs.filter((c) => ['BUILD', 'REVIEW', 'SHIP_READY'].includes(c.status)).sort((a, b) => stageRank(b.status) - stageRank(a.status))
  const next = cs.filter((c) => c.status === 'PLAN')
  const ideas = cs.filter((c) => c.status === 'IDEA')
  const paused = cs.filter((c) => c.status === 'PAUSED')
  const done = cs.filter((c) => ['SHIPPED', 'CANCELLED'].includes(c.status))
  return `
  <div class="board">
    ${col('진행 중', doing)}
    ${col('다음', next, 'PLAN')}
    ${col('아이디어', ideas, 'IDEA')}
  </div>
  ${paused.length ? `<div class="section"><div class="section-head"><h2>잠시 멈춤</h2><span class="muted small">${paused.length}개</span></div><div class="card"><div class="list">${paused.map(taskRow).join('')}</div></div></div>` : ''}
  ${done.length ? `<div class="section"><div class="section-head"><h2>끝난 일</h2><span class="muted small">${done.length}개</span></div><div class="card"><div class="list">${done.slice(0, 12).map(taskRow).join('')}</div></div></div>` : ''}
  ${msCard}
  <p class="small faint section">할 일을 누르면 상세(편집·작업 시작·단계 옮기기)가 열립니다.</p>`
}

const stageRank = (s) => ({ BUILD: 0, REVIEW: 1, SHIP_READY: 2 }[s] ?? -1)
const taskCard = (c) => `<div class="task" data-act="task" data-id="${esc(c.id)}" data-ctx="change"><div class="name">${esc(c.name)}</div><div class="meta">${chip(c.status)}${c.updated_at ? `<span class="faint small"${stamp(c.updated_at) ? ` title="마지막 수정 ${esc(stamp(c.updated_at))}"` : ''}>${esc(modified(c.updated_at) || '')}</span>` : ''}</div></div>`
const taskRow = (c) => `<div class="list-row link" data-act="task" data-id="${esc(c.id)}" data-ctx="change"><div class="main"><div class="title">${esc(c.name)}</div>${modifiedLabel(c.updated_at) ? `<div class="meta"${stamp(c.updated_at) ? ` title="마지막 수정 ${esc(stamp(c.updated_at))}"` : ''}>${esc(modifiedLabel(c.updated_at))}</div>` : ''}</div>${chip(c.status)}</div>`

async function openTaskMenu(el, id) {
  const c = item('changes', id)
  if (!c) return
  const to = (await transitionsFrom(c.status)).filter((s) => ['IDEA', 'PLAN', 'BUILD', 'REVIEW', 'SHIP_READY', 'SHIPPED', 'PAUSED', 'CANCELLED'].includes(s))
  const entries = to.map((s) => ({ label: `→ ${term(s)}`, run: () => moveChange(c, s) }))
  if (c.status === 'REVIEW') entries.unshift({ label: '승인하고 출시됨으로', run: () => approve(c) })
  if (!entries.length) entries.push({ hint: '지금 단계에서 옮길 곳이 없습니다' })
  showMenu(el, [{ hint: c.name }, { sep: true }, ...entries, { sep: true }, { label: '삭제…', run: () => deleteChange(c) }])
}

// 할 일 삭제 (확인 뒤, 되돌릴 수 없다)
async function deleteChange(c) {
  if (!confirm(`'${c.name}' 할 일을 삭제할까요? 되돌릴 수 없습니다.`)) return
  await applyOp('change', c.id, 'delete', {})
  toast(`'${c.name}' 할 일을 삭제했습니다`, 'ok')
  await reloadAndRender()
}

/* 메모·문서 삭제 (새, 2026-11-19)
 * 변경 전 정책: 메모 삭제는 메모 상세 모달의 'memo-delete' 동작 안에만 있었고, 문서 삭제는 웹에 없었다.
 * 변경 후 정책: 목록 우클릭과 상세가 같은 함수를 쓴다. 문서는 기존 delete op(target artifact)로 지운다.
 * 변경 이유: 작업보드·보고함·메모함·문서 우클릭 삭제 (사용자 처리메모 4, 2026-11-19). 앱과 웹을 같이 맞춘다.
 * 영향 범위: 그 메모·문서 하나. 되돌릴 수 없어 확인을 받는다. */
async function deleteMemo(w) {
  if (!confirm(`'${w.name}' 메모를 삭제할까요? 되돌릴 수 없습니다.`)) return
  await applyOp('workbench', w.id, 'delete', {})
  closeModal()
  toast(`'${w.name}' 메모를 삭제했습니다`, 'ok')
  await reloadAndRender()
}

async function deleteDoc(id) {
  const d = await get(`/v1/portfolio/docs/${enc(id)}`).then((r) => r.doc).catch(() => null)
  const name = d?.name || id
  if (!confirm(`'${name}' 문서를 삭제할까요? 문서 파일이 삭제됩니다.`)) return
  await applyOp('artifact', id, 'delete', {})
  toast(`'${name}' 문서를 삭제했습니다`, 'ok')
  if (location.hash.startsWith(`#/docs/${enc(id)}`)) location.hash = '#/docs'
  else await render()
}

async function moveChange(c, status) {
  await applyOp('change', c.id, 'update_status', { status }, c.revision)
  toast(`'${c.name}' → ${term(status)}`, 'ok')
  await reloadAndRender()
}

async function approve(c) {
  await post(`/v1/ws/changes/${enc(c.id)}/approve`)
  toast(`'${c.name}' 승인했습니다`, 'ok')
  await reloadAndRender()
}

async function createChange(product, title, status = 'IDEA', extra = {}) {
  let base = slug(title) || `${product}-c-${uniq()}`
  let id = base
  for (let n = 2; item('changes', id); n++) id = `${base}-${n}`
  await applyOp('change', id, 'create', { product, status: 'IDEA', name: title, ...extra })
  if (status !== 'IDEA') {
    await loadWorkspace()
    const c = item('changes', id)
    if (c) await applyOp('change', id, 'update_status', { status }, c.revision).catch((e) => toast(e.message, 'error'))
  }
  return id
}

// ---- 할 일 (모든 제품) ------------------------------------------------------

const TASK_GROUPS = [
  ['doing', '진행 중', ['BUILD', 'REVIEW', 'SHIP_READY']],
  ['next', '다음', ['PLAN']],
  ['idea', '아이디어', ['IDEA']],
  ['paused', '잠시 멈춤', ['PAUSED']],
]

function tasksPage(filter) {
  const ps = (state.portfolio?.products || []).filter((p) => !p.archived)
  /* 내 할일만 (변경, 2026-11-27) — 에이전트 작업 기록(origin=agent)은 기본 숨김. 토글로 볼 수 있다.
   * 수많은 앱을 매일 일일이 볼 수 없게, 사용자가 처리할 것만 보여준다. 출처 없는 옛 항목은 owner 로 본다. */
  // 2026-12-09: 에이전트가 마친 리뷰·출시 직전도 같이 숨긴다 — ownerTask 하나로 (앱 isAgentRecord 와 같은 규칙)
  const all = byType('changes').filter((c) => (!filter || c.product === filter) && ownerTask(c))
  const sorted = (list) => list.sort((a, b) => stageRank(b.status) - stageRank(a.status) || String(b.updated_at || '').localeCompare(String(a.updated_at || '')))
  const row = (c) => `<div class="list-row link" data-act="task" data-id="${esc(c.id)}" data-ctx="change">
    <div class="main"><div class="title">${esc(c.name)}</div>
      <div class="meta"${stamp(c.updated_at) ? ` title="마지막 수정 ${esc(stamp(c.updated_at))}"` : ''}>${[filter || !c.product ? '' : `<a href="#/p/${enc(c.product)}/work">${esc(productName(c.product))}</a>`, c.updated_at ? esc(modifiedLabel(c.updated_at) || '') : ''].filter(Boolean).join(' · ') || '&nbsp;'}</div></div>
    ${chip(c.status)}</div>`
  const groups = TASK_GROUPS.map(([key, title, sts]) => {
    const list = sorted(all.filter((c) => sts.includes(c.status)))
    if (!list.length && key === 'paused') return ''
    return `<div class="section"><div class="section-head"><h2>${title}</h2><span class="muted small">${list.length}개</span></div>
      <div class="card">${list.length ? `<div class="list">${list.map(row).join('')}</div>` : '<div class="empty">비어 있습니다.</div>'}</div></div>`
  }).join('')
  return `
  <div class="page-head">
    <div class="titles"><h1>할 일</h1><div class="subtitle">내가 처리할 할 일 · 누르면 다음 단계로 옮깁니다. 에이전트 작업 기록은 기본으로 숨깁니다.</div></div>
    ${tidyButton()}
    <button class="btn ghost sm" data-act="task-toggle-agent">${state.taskShowAgent ? '에이전트 기록 숨기기' : '에이전트 기록 보기'}</button>
    <select data-act="task-filter"><option value="">모든 제품</option>${ps.map((p) => `<option value="${esc(p.id)}"${p.id === filter ? ' selected' : ''}>${esc(p.name)}</option>`).join('')}</select>
  </div>
  ${filter ? `<form class="card quick-add" data-act="quick-add" data-product="${esc(filter)}" data-status="IDEA" style="padding:12px 16px"><input name="title" placeholder="${esc(productName(filter))}에 할 일 추가 — Enter" autocomplete="off"></form>` : ''}
  ${groups}`
}


// ---- 웹에 옮긴 xita 데스크탑 화면 (2026-11-03) -------------------------------------
/* 변경 전 정책: xita 웹에는 할 일 상세·제품별 만드는 중·새 제품·제품 삭제/보관·출시 체크·마일스톤·인사이트 작성·
 *   결정 대체·메모 편집·기억·위임 설정·다른 기기 주소가 없었다 (xita 데스크탑에만 있었다).
 * 변경 후 정책: 같은 데몬 API(`/v1/ws/*`·`/v1/runs`·`/v1/memory`·`/v1/web`)로 웹에도 둔다. 이 맥 파일을 직접 만지는 것
 *   (Finder·Terminal.app 열기, 저장소 폴더 휴지통 이동)은 브라우저에서 할 수 없어 뺐다.
 * 변경 이유: 웹에 미반영된 UI·기능 반영 (소유자 요청 2026-11-03).
 * 영향 범위: xita 웹 화면만. 데이터 규칙은 xita 데스크탑과 같다. */

const PRIORITY = [['low', '나중'], ['normal', '보통'], ['high', '높음'], ['critical', '최우선']]
const unq = (v) => (v && v !== 'null' ? String(v).replace(/^['"]|['"]$/g, '') : '')

/** 할 일 상세: 요구사항 편집 · 단계 옮기기 · 작업 시작 · 터미널 · 승인 · 삭제 */
async function openTaskDetail(id) {
  const c = item('changes', id)
  if (!c) return
  state.docs.delete(`change/${id}`)
  const d = await docFields('change', id)
  const f = d.fields
  const r = runOf(id)
  const area = (k, label, rows) => `<div class="field" style="grid-column:1/-1"><label>${label}</label><textarea name="${k}" rows="${rows}">${esc(unq(f[k]))}</textarea></div>`
  openModal(`<form data-act="task-save" data-id="${esc(id)}">
    <div class="card-head"><h3>${esc(c.name)}</h3><span class="spacer"></span>${chip(c.status)}<button type="button" class="btn ghost sm" data-close>닫기</button></div>
    <div class="small muted" style="margin-bottom:10px">${esc(productName(c.product))}${c.updated_at ? ` · ${esc(ago(c.updated_at))}` : ''}${r ? ` · 작업 터미널 ${r.exited ? runEndLabel(r) : '실행 중'}` : ''}</div>
    <div class="modal-list"><div class="form-grid">
      <div class="field" style="grid-column:1/-1"><label>제목</label><input name="name" value="${esc(unq(f.name) || c.name)}"></div>
      ${area('intent', '왜 만드나', 2)}${area('goal', '끝나면 무엇이 달라지나', 2)}${area('context', '배경', 3)}${area('scope', '범위', 3)}${area('acceptance', '완료 기준', 3)}
      <div class="field"><label>중요도</label><select name="priority">${PRIORITY.map(([k, l]) => `<option value="${k}"${k === (unq(f.priority) || 'normal') ? ' selected' : ''}>${l}</option>`).join('')}</select></div>
    </div></div>
    <div class="row wrap" style="gap:8px;margin-top:14px">
      <button type="button" class="btn sm" data-act="task-move" data-id="${esc(id)}">단계 옮기기</button>
      ${c.status === 'REVIEW' ? `<button type="button" class="btn sm" data-act="task-approve" data-id="${esc(id)}">승인하고 출시됨으로</button>` : ''}
      ${!['SHIPPED', 'CANCELLED'].includes(c.status) && (!r || r.exited) && !state.runsError ? `<button type="button" class="btn sm" data-act="task-run" data-id="${esc(id)}">작업 시작</button>` : ''}
      ${r ? `<button type="button" class="btn sm" data-act="run-open" data-id="${esc(r.id)}" data-name="${esc(c.name)}">터미널</button>` : ''}
      <button type="button" class="btn ghost sm danger" data-act="task-delete" data-id="${esc(id)}">삭제</button>
      <span class="spacer"></span><button class="btn primary">저장</button>
    </div></form>`)
  document.querySelector('#modal .modal').classList.add('wide')
}

async function saveTaskDetail(f) {
  const c = item('changes', f.dataset.id)
  if (!c) return
  const before = (await docFields('change', c.id)).fields
  const fields = {}
  for (const k of ['name', 'intent', 'goal', 'context', 'scope', 'acceptance', 'priority']) {
    const v = f.elements[k].value.trim()
    if (v !== unq(before[k])) fields[k] = v
  }
  if (!Object.keys(fields).length) return toast('바뀐 것이 없습니다', 'ok')
  await applyOp('change', c.id, 'update_field', fields, c.revision)
  state.docs.delete(`change/${c.id}`)
  closeModal()
  toast('저장했습니다', 'ok')
  await reloadAndRender()
}

/** 제품의 만드는 중: 작업 터미널이 있는 할 일 + 만드는 중·리뷰·출시 직전 */
async function buildingTab(id) {
  await loadRuns()
  const mine = (state.runs || []).filter((r) => r.product === id)
  const doing = byType('changes').filter((c) => c.product === id && ['BUILD', 'REVIEW', 'SHIP_READY'].includes(c.status))
  const ids = [...new Set([...mine.map((r) => r.change), ...doing.map((c) => c.id)])]
  const cards = ids.map((cid) => item('changes', cid)).filter(Boolean)
  const plans = byType('changes').filter((c) => c.product === id && ['PLAN', 'IDEA'].includes(c.status)).slice(0, 8)
  setTimeout(() => {
    // 만드는 중을 보고 있는 동안만 5초마다 다시 그린다 — 주소로 들어온 경우와 사이드바에서 마지막 화면으로 열린 경우 둘 다
    const onBuilding = location.hash.startsWith(`#/p/${enc(id)}/building`) || (location.hash === `#/p/${enc(id)}` && wsMode.get(id) === 'building')
    if (onBuilding && !document.getElementById('modal')) render()
  }, 5000)
  return `
  ${state.runsError ? `<div class="card empty small">작업 터미널을 불러오지 못했습니다 · ${esc(state.runsError)}</div>` : ''}
  <div class="section-head"><h2>진행 중</h2><span class="muted small">에이전트 실행 ${mine.filter((r) => !r.exited).length}</span></div>
  <div class="bcol-list" style="max-width:720px">${cards.map((c) => boardCard(c, c.status === 'BUILD' ? 'BUILD' : c.status)).join('') || '<div class="card empty">만드는 중인 할 일이 없습니다 — 아래에서 작업을 시작하면 여기서 터미널을 봅니다.</div>'}</div>
  ${plans.length ? `<div class="section"><div class="section-head"><h2>시작할 수 있는 할 일</h2></div><div class="bcol-list" style="max-width:720px">${plans.map((c) => boardCard(c, 'PLAN')).join('')}</div></div>` : ''}`
}

function openNewProduct() {
  openModal(`<form data-act="product-create">
    <div class="card-head"><h3>새 제품</h3><button type="button" class="btn ghost sm" data-close>취소</button></div>
    <div class="form-grid">
      <div class="field"><label>이름</label><input name="name" required autocomplete="off"></div>
      <div class="field"><label>종류</label><select name="app_type"><option value="">자동</option>${APP_TYPES.map(([k, l]) => `<option value="${k}">${l}</option>`).join('')}</select></div>
      <div class="field" style="grid-column:1/-1"><label>저장소 폴더 (이 맥의 경로, 선택)</label><input name="repo_path" placeholder="/Users/…/my-app" autocomplete="off"></div>
      <div class="field" style="grid-column:1/-1"><label>무엇을 하나 (선택)</label><input name="description" autocomplete="off"></div>
    </div>
    <label class="row small" style="margin-top:10px"><input type="checkbox" name="checklist" checked> 출시 준비 체크 목록 만들기</label>
    <div class="row" style="margin-top:14px"><span class="spacer"></span><button class="btn primary">만들기</button></div></form>`)
}

async function createProduct(f) {
  const name = f.elements.name.value.trim()
  if (!name) return
  let id = slug(name) || `p-${uniq()}`
  for (let n = 2; item('products', id); n++) id = `${slug(name) || 'p'}-${n}`
  const type = f.elements.app_type.value
  const fields = { name, status: 'production' }
  if (type) fields.app_type = type
  for (const k of ['repo_path', 'description']) if (f.elements[k].value.trim()) fields[k] = f.elements[k].value.trim()
  await applyOp('product', id, 'create', fields)
  if (f.elements.checklist.checked) {
    await post(`/v1/ws/ship-template/${enc(id)}`, { product_type: ['WEB', 'SERVER'].includes(type) ? 'WEB_SAAS' : 'MOBILE_SAAS' }).catch(() => {})
  }
  closeModal()
  toast(`${name} 를 만들었습니다`, 'ok')
  await reloadAndRender(true)
  location.hash = `#/p/${enc(id)}/info`
}

const PLURAL_TARGET = { changes: 'change', milestones: 'milestone', releases: 'release', decisions: 'decision', insights: 'insight', capabilities: 'capability', readiness: 'readiness', references: 'reference', dispatches: 'dispatch', artifacts: 'artifact', reviews: 'review', proposals: 'proposal', patches: 'patch' }

function openDeleteProduct(id) {
  const n = state.items.filter((i) => i.product === id && PLURAL_TARGET[i.type]).length
  openModal(`<div class="card-head"><h3>${esc(productName(id))} 삭제</h3><button class="btn ghost sm" data-close>취소</button></div>
    <p class="small muted">되돌릴 수 없습니다. 저장소 폴더(코드)는 브라우저에서 지우지 않습니다 — 필요하면 이 맥에서 직접 지우세요.</p>
    <div class="list">
      <div class="list-row"><div class="main"><div class="title">제품만 삭제</div><div class="meta">할 일·출시·결정 등 기록 ${n}개는 남습니다</div></div><button class="btn sm danger" data-act="product-delete-go" data-id="${esc(id)}" data-mode="product">삭제</button></div>
      <div class="list-row"><div class="main"><div class="title">기록까지 모두 삭제</div><div class="meta">제품과 그 제품의 기록 ${n}개를 모두 지웁니다</div></div><button class="btn sm danger" data-act="product-delete-go" data-id="${esc(id)}" data-mode="all">모두 삭제</button></div>
    </div>`)
}

async function deleteProduct(id, all) {
  if (!confirm(all ? '제품과 기록을 모두 지웁니다. 계속할까요?' : '제품을 지웁니다. 계속할까요?')) return
  if (all) {
    for (const i of state.items.filter((x) => x.product === id && PLURAL_TARGET[x.type])) {
      await applyOp(PLURAL_TARGET[i.type], i.id, 'delete', {}).catch(() => {})
    }
  }
  await applyOp('product', id, 'delete', {})
  closeModal()
  toast('삭제했습니다', 'ok')
  location.hash = '#/home'
  await reloadAndRender(true)
}

async function releaseAddChange(el) {
  const r = item('releases', el.dataset.id)
  if (!r) return
  const f = (await docFields('release', r.id)).fields
  const have = (f.change_ids || '').split(';').filter((x) => x && x !== 'null')
  const cands = byType('changes').filter((c) => c.product === r.product && !have.includes(c.id) && c.status !== 'CANCELLED')
  showMenu(el, cands.length ? [{ hint: '이 출시에 넣을 할 일' }, { sep: true }, ...cands.map((c) => ({
    label: `${c.name} · ${term(c.status)}`,
    run: async () => {
      await applyOp('release', r.id, 'update_field', { change_ids: [...have, c.id].join(';') }, r.revision)
      state.docs.delete(`release/${r.id}`)
      toast('넣었습니다', 'ok')
      await reloadAndRender()
    },
  }))] : [{ hint: '넣을 할 일이 없습니다' }])
}

async function readinessCard(id, p) {
  const groups = byType('readiness').filter((g) => g.product === id)
  if (!groups.length) {
    const type = ['WEB', 'SERVER'].includes(String(p?.app_type || '').toUpperCase()) ? 'WEB_SAAS' : 'MOBILE_SAAS'
    return `<div class="card section"><div class="card-head"><h3>출시 준비 체크</h3></div>
      <p class="small muted">스토어 출시 전에 챙길 것(개인정보처리방침·스토어 문구·심사 자료 등)을 체크 목록으로 만듭니다.</p>
      <button class="btn sm" data-act="readiness-make" data-product="${esc(id)}" data-type="${type}">체크 목록 만들기</button></div>`
  }
  const [sum, docs] = await Promise.all([
    get(`/v1/ws/readiness/${enc(id)}`).catch(() => ({ overall: 0, blockers: [] })),
    Promise.all(groups.map((g) => docFields('readiness', g.id))),
  ])
  const ico = { DONE: '●', IN_PROGRESS: '◐', BLOCKED: '✕' }
  return `<div class="card section"><div class="card-head"><h3>출시 준비 체크</h3><span class="muted small">${int(sum.overall)}%</span></div>
    <div class="bar" style="margin-bottom:10px"><i style="width:${Math.max(0, Math.min(100, sum.overall || 0))}%"></i></div>
    ${(sum.blockers || []).map((b) => `<div class="small down">✕ ${esc(b)}</div>`).join('')}
    <div class="small faint" style="margin:6px 0">항목을 누를 때마다 대기 → 진행 → 완료로 바뀝니다</div>
    ${groups.map((g, i) => {
      const kind = unq(docs[i].fields.kind) || g.name
      const items = String(docs[i].fields.items || '').split(',').map((x) => x.trim()).filter((x) => x.includes('|'))
      return `<div style="margin-top:8px"><div class="small" style="font-weight:600">${esc(kind)}</div>${items.map((line) => {
        const [name, st = 'PENDING', pr = '0'] = line.split('|')
        return `<div class="row small link" data-act="readiness-cycle" data-product="${esc(id)}" data-kind="${esc(kind)}" data-item="${esc(name)}" data-status="${esc(st)}" style="gap:8px;padding:3px 0"><span style="color:${st === 'DONE' ? 'var(--green)' : st === 'BLOCKED' ? 'var(--red)' : st === 'IN_PROGRESS' ? 'var(--blue)' : 'var(--text-3)'}">${ico[st] || '○'}</span><span style="flex:1">${esc(name)}</span><span class="faint">${esc(pr)}%</span></div>`
      }).join('')}</div>`
    }).join('')}</div>`
}

async function milestonesCard(id) {
  const ms = byType('milestones').filter((m) => m.product === id)
  const docs = await Promise.all(ms.map((m) => docFields('milestone', m.id)))
  const rows = ms.map((m, i) => ({ m, f: docs[i].fields })).sort((a, b) => String(unq(a.f.target_date) || '9999').localeCompare(String(unq(b.f.target_date) || '9999')))
  return `<div class="card section"><div class="card-head"><h3>마일스톤</h3><span class="muted small">${ms.length}</span></div>
    ${rows.length ? `<div class="list">${rows.map(({ m, f }) => `<div class="list-row"><div class="main"><div class="title">${esc(m.name)}</div>
      <div class="meta">${esc(unq(f.target_date).slice(0, 10) || '날짜 없음')}${unq(f.description) ? ` · ${esc(unq(f.description))}` : ''}</div></div>
      <button class="btn ghost sm" data-act="milestone-status" data-id="${esc(m.id)}" title="예정 → 진행 → 완료">${esc(term(String(m.status || 'planned').toUpperCase()))}</button></div>`).join('')}</div>` : '<div class="empty small">마일스톤이 없습니다.</div>'}
    <form class="row wrap" data-act="milestone-add" data-product="${esc(id)}" style="gap:8px;margin-top:10px">
      <input name="name" placeholder="마일스톤 이름" style="flex:1;min-width:160px" autocomplete="off"><input name="date" type="date"><button class="btn sm">추가</button></form></div>`
}

async function openMemo(id) {
  const w = item('workbench', id)
  if (!w) return
  state.docs.delete(`workbench/${id}`)
  const d = await docFields('workbench', id)
  openModal(`<form data-act="memo-save" data-id="${esc(id)}">
    <div class="card-head"><h3>메모</h3><button type="button" class="btn ghost sm" data-close>닫기</button></div>
    <div class="stack-lg"><input name="title" value="${esc(w.name)}"><textarea name="body" rows="8">${esc(d.body || '')}</textarea></div>
    <div class="row" style="margin-top:12px;gap:8px"><button type="button" class="btn ghost sm danger" data-act="memo-delete" data-id="${esc(id)}">삭제</button><span class="spacer"></span><button class="btn primary">저장</button></div></form>`)
}

/* 에이전트 기억 카드 제거 (변경, 2026-11-20)
 * 변경 전 정책: 설정에서 /v1/memory 기억을 보고·추가·고치고·지웠다(memoryCard·openMemoryEditor·mem-edit/delete/save).
 * 변경 후 정책: 기억 보기·편집을 웹에서 뺀다. 기억은 CLI 에이전트가 자율 관리한다.
 * 변경 이유: 앱·웹은 제품 관리 전용 — CLI가 알아서 관리하는 기억은 볼 필요 없다 (사용자 2026-11-20).
 * 영향 범위: 설정 화면. /v1/memory API 자체는 에이전트가 계속 쓴다. */

async function webAccessCard() {
  const [w, ws] = await Promise.all([get('/v1/web').catch(() => ({})), get('/v1/ws/settings').catch(() => ({ settings: {} }))])
  const st = ws.settings || {}
  return `<div class="grid-2 section">
    <div class="card"><div class="card-head"><h3>다른 기기에서 (Tailscale)</h3></div>
      ${w.remote ? `<div class="mono small" style="word-break:break-all">${esc(w.remote)}</div>
        <p class="small muted">내 Tailscale 기기에서 이 주소를 열면 바로 xita 웹이 뜹니다.</p>
        <button class="btn sm" data-act="copy-remote" data-url="${esc(w.remote)}">토큰 붙은 주소 복사</button>`
        : '<div class="empty small">이 맥에 Tailscale 주소가 없습니다 — Tailscale 을 켜면 1분 안에 열립니다.</div>'}
    </div>
    <form class="card" data-act="agent-settings"><div class="card-head"><h3>에이전트에게 맡기기</h3></div>
      <div class="field"><label>실행 명령</label><input name="agentCmd" value="${esc(st.agentCmd || '')}" placeholder="xita"></div>
      <div class="small faint">비우면 xita 가 '/work <할 일>' 로 맡습니다. claude·codex 등을 적으면 위임 문서를 읽고 하라는 말과 함께 실행합니다.</div>
      <div class="field" style="margin-top:8px"><label>기본 전달 폴더</label><input name="defaultDest" value="${esc(st.defaultDest || '')}" placeholder="~/Desktop"></div>
      <div class="row" style="margin-top:10px"><span class="spacer"></span><button class="btn sm primary">저장</button></div></form>
  </div>`
}

// ---- 웹 이름·아이콘 -------------------------------------------------------------
/* 웹 이름·아이콘 (새)
 * 변경 전 정책: 탭 이름은 'Xita' 고정이었고 파비콘·홈 화면 아이콘이 없었다. 사이드바는 'X' 마크와 'Xita' 글자였다.
 * 변경 후 정책: 설정 › '웹 이름·아이콘' 카드에서 이름과 아이콘(기본 · 이미지 PNG/JPEG/SVG 1MB · 글자+배경색)을 골라
 *   데몬 `PUT /v1/web/brand` 로 저장한다. 홈 화면용 512px PNG 는 이 화면이 canvas 로 그려 같이 보낸다 — 글자는 둥근 사각형
 *   바탕(한 변 × 0.27 모서리) 가운데에, 글자색은 바탕 밝기(YIQ 160)로 흰색·검정 (데몬·xita 데스크탑과 같은 기준).
 *   SVG 가 canvas 를 막으면 PNG 없이 보내고 데몬이 SVG 를 그대로 쓴다. 시작할 때와 저장한 뒤 탭 제목·파비콘·사이드바를 바꾼다.
 * 변경 이유: 설정에서 xita 웹 이름과 아이콘을 바꾸게 (소유자 2026-11-13). xita 데스크탑 설정에서 바꿔도 같은 값이다.
 * 영향 범위: 설정 화면의 새 카드, 탭 제목·파비콘·홈 화면 아이콘·사이드바 브랜드. 옛 데몬은 경로가 없어 카드에 안내만 보인다. */
const BRAND_DEFAULT_TITLE = 'Xita'
const BRAND_DEFAULT_COLOR = '#0A84FF'
const BRAND_IMAGE_MAX = 1024 * 1024
const BRAND_MIMES = { png: 'image/png', jpg: 'image/jpeg', jpeg: 'image/jpeg', svg: 'image/svg+xml' }
const BRAND_FONT = '-apple-system, BlinkMacSystemFont, "Apple Color Emoji", "Segoe UI Emoji", "Segoe UI", Helvetica, Arial, sans-serif'
// 데몬 내장 기본 아이콘과 같은 모양 (미리보기용)
const BRAND_DEFAULT_SVG = `<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512" viewBox="0 0 512 512"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#5E5CE6"/><stop offset="1" stop-color="#0A84FF"/></linearGradient></defs><rect width="512" height="512" rx="138" fill="url(#g)"/><text x="256" y="256" dominant-baseline="central" text-anchor="middle" font-family="-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif" font-weight="700" font-size="256" fill="#FFFFFF">X</text></svg>`
const BRAND_DEFAULT_URL = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(BRAND_DEFAULT_SVG)}`
let brandSaved = null // 데몬에 저장된 값 (GET /v1/web/brand)
let brandDraft = null // 카드에서 고르는 중인 값 { kind, file, text, color }

/* 탭 제목 상태 (새, 2026-11-14)
 * 변경 전 정책: 탭 제목은 브랜드 이름으로만 정했다.
 * 변경 후 정책: 채팅이 돌면 제목 앞에 "작업 중 · ", 확인을 기다리면 "승인 대기 · ", 에이전트의 질문을 기다리면 "질문 대기 · ",
 *   탭이 숨은 채 턴이 끝나면 탭을 다시 볼 때까지 "완료 · " 를 붙인다 (여러 채팅이면 승인 대기 > 질문 대기 > 작업 중 > 완료 순).
 *   브랜드 제목은 base 로 둔다.
 * 변경 이유: 다른 탭에서도 진행을 알게 (2026-11-14).
 * 영향 범위: xita 웹 탭 제목. */
const chatTitle = {
  base: null,
  states: new Map(),
  set(ws, s) {
    if (s) this.states.set(ws, s)
    else this.states.delete(ws)
    this.apply()
  },
  apply() {
    if (this.base == null) this.base = document.title
    const all = [...this.states.values()]
    const pre = all.includes('approval') ? '승인 대기 · ' : all.includes('question') ? '질문 대기 · ' : all.includes('busy') ? '작업 중 · ' : all.includes('done') ? '완료 · ' : ''
    document.title = pre + this.base
  },
}
document.addEventListener('visibilitychange', () => {
  if (document.hidden) return
  for (const [ws, s] of chatTitle.states) if (s === 'done') chatTitle.states.delete(ws)
  chatTitle.apply()
})

/** 탭 제목·파비콘·홈 화면 아이콘·사이드바를 저장된 값으로 */
function applyBrand(b) {
  if (!b?.icon) return
  brandSaved = b
  const title = b.title || BRAND_DEFAULT_TITLE
  const v = b.icon.version || 0
  chatTitle.base = title
  chatTitle.apply()
  // href 만 바꾸면 파비콘을 다시 받지 않는 브라우저가 있어 링크를 새로 단다
  for (const [rel, path] of [['icon', '/app/icon'], ['apple-touch-icon', '/app/icon.png']]) {
    document.head.querySelectorAll(`link[rel="${rel}"]`).forEach((l) => l.remove())
    document.head.appendChild(Object.assign(document.createElement('link'), { rel, href: `${path}?v=${v}` }))
  }
  const meta = document.head.querySelector('meta[name="apple-mobile-web-app-title"]')
  if (meta) meta.content = title
  const mark = $('#brand-mark')
  if (mark) mark.src = `/app/icon?v=${v}`
  const name = $('#brand-name')
  if (name) name.textContent = title
}

// 시작할 때 한 번 (데몬이 index 에 넣어 준 값과 같지만, 캐시된 페이지·다른 기기에서 바뀐 값을 맞춘다)
if (token) get('/v1/web/brand').then(applyBrand, () => {})

/** 배경색에 맞는 글자색 (데몬 `ink`·xita 데스크탑과 같은 YIQ 160 기준) */
function brandInk(hex) {
  const n = parseInt(String(hex).slice(1), 16) || 0
  return ((n >> 16) & 255) * 299 + ((n >> 8) & 255) * 587 + (n & 255) * 114 >= 160000 ? '#111111' : '#FFFFFF'
}

function brandGlyphs(s) {
  try { return [...new Intl.Segmenter().segment(s)].length } catch { return Array.from(s).length }
}

/** 둥근 사각형 바탕 + 가운데 글자 (두 글자면 조금 작게 — 데몬 SVG 와 같은 비율) */
function brandTextCanvas(text, color, size = 512) {
  const c = Object.assign(document.createElement('canvas'), { width: size, height: size })
  const g = c.getContext('2d')
  const r = size * 0.27
  g.beginPath()
  g.moveTo(r, 0)
  g.arcTo(size, 0, size, size, r)
  g.arcTo(size, size, 0, size, r)
  g.arcTo(0, size, 0, 0, r)
  g.arcTo(0, 0, size, 0, r)
  g.closePath()
  g.fillStyle = color
  g.fill()
  g.font = `700 ${Math.round((size * (brandGlyphs(text) >= 2 ? 220 : 300)) / 512)}px ${BRAND_FONT}`
  g.textAlign = 'center'
  g.textBaseline = 'alphabetic'
  const m = g.measureText(text)
  const asc = m.actualBoundingBoxAscent ?? size * 0.35
  const desc = m.actualBoundingBoxDescent ?? 0
  const left = m.actualBoundingBoxLeft ?? 0
  const right = m.actualBoundingBoxRight ?? 0
  g.fillStyle = brandInk(color)
  g.fillText(text, size / 2 + (left - right) / 2, size / 2 + (asc - desc) / 2)
  return c
}

/** canvas → base64 PNG. SVG 가 canvas 를 막으면(보안 오류) null — 데몬이 SVG 원본을 쓴다 */
function brandPng(c) {
  try { return c.toDataURL('image/png').split(',')[1] || null } catch { return null }
}

/** 고른 이미지를 512px 정사각형 PNG 로: 사진은 가운데를 잘라 채우고, SVG 는 비율을 지켜 안에 넣는다 */
async function brandImagePng(url, svg) {
  const img = await new Promise((ok, no) => {
    const i = new Image()
    i.onload = () => ok(i)
    i.onerror = () => no(new ApiError('이미지를 읽지 못했습니다 — 깨진 파일인지 확인하세요'))
    i.src = url
  })
  const c = Object.assign(document.createElement('canvas'), { width: 512, height: 512 })
  const g = c.getContext('2d')
  const w = img.naturalWidth, h = img.naturalHeight
  if (!w || !h) g.drawImage(img, 0, 0, 512, 512)
  else if (svg) {
    const s = 512 / Math.max(w, h)
    g.drawImage(img, (512 - w * s) / 2, (512 - h * s) / 2, w * s, h * s)
  } else {
    const s = Math.min(w, h)
    g.drawImage(img, (w - s) / 2, (h - s) / 2, s, s, 0, 0, 512, 512)
  }
  return brandPng(c)
}

function brandPreviewUrl() {
  const d = brandDraft
  if (d.kind === 'image') {
    if (d.file) return d.file.url
    if (brandSaved?.icon.kind === 'image') return `/app/icon?v=${brandSaved.icon.version}`
    return BRAND_DEFAULT_URL
  }
  if (d.kind === 'text') return brandTextCanvas(d.text.trim() || 'X', d.color, 128).toDataURL('image/png')
  return BRAND_DEFAULT_URL
}

/** 입력 → 고르는 값, 그리고 탭·패널·미리보기 */
function brandSync(f) {
  if (!brandDraft) return
  brandDraft.text = f.elements.icon_text.value
  brandDraft.color = f.elements.icon_color.value.toUpperCase()
  f.querySelectorAll('[data-brand-kind]').forEach((b) => b.classList.toggle('on', b.dataset.brandKind === brandDraft.kind))
  f.querySelectorAll('[data-brand-pane]').forEach((p) => { p.style.display = p.dataset.brandPane === brandDraft.kind ? '' : 'none' })
  const url = brandPreviewUrl()
  f.querySelectorAll('img[data-brand-prev]').forEach((i) => { i.src = url })
  const title = f.elements.title.value.trim() || BRAND_DEFAULT_TITLE
  f.querySelectorAll('[data-brand-prev-name]').forEach((s) => { s.textContent = title })
}

async function brandPick(input) {
  const file = input.files?.[0]
  if (!file) return
  const ext = (file.name.split('.').pop() || '').toLowerCase()
  const mime = Object.values(BRAND_MIMES).includes(file.type) ? file.type : BRAND_MIMES[ext]
  if (!mime) { input.value = ''; throw new ApiError('PNG · JPEG · SVG 파일만 쓸 수 있습니다') }
  if (file.size > BRAND_IMAGE_MAX) { input.value = ''; throw new ApiError('1MB 이하 파일을 고르세요') }
  const read = await new Promise((ok, no) => {
    const r = new FileReader()
    r.onload = () => ok(String(r.result))
    r.onerror = () => no(new ApiError('파일을 읽지 못했습니다'))
    r.readAsDataURL(file)
  })
  const data = read.split(',')[1] || ''
  // 파일 형식 정보가 비어 있으면(일부 SVG) 확장자로 정한 형식으로 다시 붙인다
  brandDraft.file = { mime, data, url: `data:${mime};base64,${data}` }
  brandSync(input.form)
}

async function brandSave(f) {
  brandSync(f)
  const d = brandDraft
  const saved = brandSaved?.icon || { kind: 'default' }
  const body = { title: f.elements.title.value.trim() || null }
  if (d.kind === 'image') {
    if (d.file) body.icon = { kind: 'image', mime: d.file.mime, data: d.file.data, png: await brandImagePng(d.file.url, d.file.mime === 'image/svg+xml') }
    else if (saved.kind !== 'image') throw new ApiError('이미지 파일을 고르세요')
  } else if (d.kind === 'text') {
    const text = d.text.trim()
    if (!text) throw new ApiError('아이콘 글자를 적으세요')
    if (brandGlyphs(text) > 2) throw new ApiError('아이콘 글자는 1~2자(또는 이모지 하나)까지입니다')
    body.icon = { kind: 'text', text, color: d.color, png: brandPng(brandTextCanvas(text, d.color)) }
  } else if (saved.kind !== 'default') body.icon = { kind: 'default' }
  applyBrand(await put('/v1/web/brand', body))
  toast('웹 이름·아이콘을 저장했습니다', 'ok')
  render()
}

async function brandReset() {
  if (!confirm('웹 이름과 아이콘을 기본(Xita)으로 되돌릴까요? 올린 이미지는 지워집니다.')) return
  applyBrand(await put('/v1/web/brand', { title: null, icon: { kind: 'default' } }))
  toast('기본 이름·아이콘으로 되돌렸습니다', 'ok')
  render()
}

async function webBrandCard() {
  const b = await get('/v1/web/brand').catch(() => null)
  const head = '<div class="card-head"><h3>웹 이름·아이콘</h3><span class="muted small">탭 · 즐겨찾기 · 홈 화면</span></div>'
  if (!b?.icon) return `<div class="card section">${head}<div class="empty">데몬이 이 설정을 모릅니다 — 데몬을 업데이트하면 쓸 수 있습니다.</div></div>`
  applyBrand(b)
  brandDraft = { kind: b.icon.kind, file: null, text: b.icon.text || 'X', color: (b.icon.color || BRAND_DEFAULT_COLOR).toUpperCase() }
  const d = brandDraft
  const pane = (k) => (d.kind === k ? '' : ' style="display:none"')
  const prev = `/app/icon?v=${b.icon.version || 0}`
  return `<form class="card section" data-brand-form>
    ${head}
    <div class="brand-edit">
      <div class="stack-lg">
        <div class="field"><label>이름</label><input name="title" maxlength="40" value="${esc(b.title)}" placeholder="${BRAND_DEFAULT_TITLE}" autocomplete="off"></div>
        <div class="field"><label>아이콘</label><div><div class="segmented">${[['default', '기본'], ['image', '이미지'], ['text', '글자']]
          .map(([k, l]) => `<button type="button" data-brand-kind="${k}" class="${k === d.kind ? 'on' : ''}">${l}</button>`).join('')}</div></div></div>
        <div class="field" data-brand-pane="image"${pane('image')}><label>이미지 파일</label>
          <input type="file" name="icon_file" accept="image/png,image/jpeg,image/svg+xml,.png,.jpg,.jpeg,.svg">
          <span class="small faint">PNG · JPEG · SVG, 1MB 이하. 정사각형이 좋고, 사진은 가운데를 잘라 씁니다.${b.icon.kind === 'image' ? ' 고르지 않으면 지금 이미지를 그대로 씁니다.' : ''}</span></div>
        <div class="field" data-brand-pane="text"${pane('text')}><label>글자 · 배경색</label>
          <div class="row"><input name="icon_text" value="${esc(d.text)}" maxlength="16" placeholder="X" style="width:120px" autocomplete="off">
            <input type="color" class="brand-color" name="icon_color" value="${esc(d.color.toLowerCase())}" aria-label="배경색"></div>
          <span class="small faint">1~2글자 또는 이모지 하나. 글자색은 배경 밝기에 맞춰 흰색·검정으로 정해집니다.</span></div>
      </div>
      <div class="brand-preview" aria-label="미리보기">
        <img class="big" data-brand-prev src="${prev}" alt="홈 화면 아이콘 미리보기">
        <div class="side"><img data-brand-prev src="${prev}" alt=""><span class="ellipsis" data-brand-prev-name>${esc(b.title)}</span></div>
        <div class="tab"><img data-brand-prev src="${prev}" alt=""><span class="ellipsis" data-brand-prev-name>${esc(b.title)}</span></div>
      </div>
    </div>
    <p class="small faint" style="margin:12px 0 0">브라우저 탭·즐겨찾기·홈 화면에 보이는 이름과 아이콘입니다. xita 데스크탑 설정 › xita 웹에서 바꿔도 같습니다. 앱 자체 아이콘은 그대로입니다.</p>
    <div class="row" style="margin-top:16px"><button type="button" class="btn" data-brand-reset>기본으로 되돌리기</button><span class="spacer"></span><button class="btn primary">저장</button></div>
  </form>`
}

// 카드 안 동작은 여기서만 받는다 (form 에 data-act 가 없어 공용 처리기는 지나친다)
document.addEventListener('click', (ev) => {
  const f = ev.target.closest?.('form[data-brand-form]')
  if (!f || !brandDraft) return
  const k = ev.target.closest('[data-brand-kind]')
  if (k) { brandDraft.kind = k.dataset.brandKind; brandSync(f); return }
  if (ev.target.closest('[data-brand-reset]')) guard(brandReset)
})
document.addEventListener('input', (ev) => {
  const f = ev.target.closest?.('form[data-brand-form]')
  if (f && ev.target.name !== 'icon_file') brandSync(f)
})
document.addEventListener('change', (ev) => {
  if (ev.target.matches?.('form[data-brand-form] input[name="icon_file"]')) guard(() => brandPick(ev.target))
})
document.addEventListener('submit', (ev) => {
  const f = ev.target.closest?.('form[data-brand-form]')
  if (!f) return
  ev.preventDefault()
  const btn = f.querySelector('button.primary')
  if (btn) btn.disabled = true
  guard(() => brandSave(f)).finally(() => { if (btn?.isConnected) btn.disabled = false })
})

// ---- 작업 보드 ----------------------------------------------------------------
/* 작업 보드 (새)
 * 변경 전 정책: xita 웹에는 할 일 목록(상태별 묶음)만 있었고, 데몬이 띄운 작업 터미널(`/v1/runs`)을 볼 곳이 없었다.
 * 변경 후 정책: '작업 보드' — 모든 제품의 할 일을 다음 · 만드는 중 · 리뷰 · 출시 직전 열로 놓고 카드마다 작업 터미널 상태를 보인다.
 *   카드에서 작업 터미널을 열어 보고 입력하거나(xterm, 데몬 출력 SSE), 모델·effort 를 골라 작업을 시작한다 (xita 데스크탑과 같은 API).
 *   다른 기기에서도 토큰과 xita 웹이 켜져 있으면 같은 터미널을 보고 시작한다.
 * 변경 이유: 작업 중인 내역을 한눈에 볼 보드를 xita 웹에도 (소유자 요청 2026-11-02).
 * 영향 범위: 새 화면·새 동작만. */
const BOARD_COLS = [['PLAN', '다음', 'var(--purple)'], ['BUILD', '만드는 중', 'var(--blue)'], ['REVIEW', '리뷰', 'var(--orange)'], ['SHIP_READY', '출시 직전', 'var(--green)']]
async function loadAutopilot() {
  state.autopilot = await get('/v1/portfolio/autopilot').catch(() => null)
  if (state.autopilot?.running) pollAutopilot()
}

let apTimer = null
function pollAutopilot() {
  if (apTimer) return
  apTimer = setInterval(async () => {
    const ap = await get('/v1/portfolio/autopilot').catch(() => null)
    if (!ap || ap.running) return
    clearInterval(apTimer)
    apTimer = null
    state.autopilot = ap
    const x = ap.result || {}
    toast(`자동 정리 끝: 출시·버전 ${x.synced || 0} · 마친 일 닫음 ${x.closed || 0} · 할 일 정리 ${x.judged || 0} · 새 제안 ${x.new_tasks || 0} · 제품 아이디어 ${x.product_ideas || 0}`, 'ok')
    await reloadAndRender(true)
  }, 10000)
}

// 자동 정리 기록 종류 (보고함 '확인할 보고' 의 기록 줄이 쓴다 — 옛 현황 '자동 정리' 카드는 보고함으로 옮겼다)
const AP_KIND = { release: '출시', move: '할 일', version: '버전', new: '새 할 일', judge: '판정', undo: '되돌림', research: '경쟁 조사', review: '코드 리뷰', idea: '제품 아이디어', triage: '정리', issues: '이슈 정리' }

/* 새 제품 아이디어 카드 (새): 자가 관리가 GitHub 트렌딩·Show HN·경쟁 앱 조사에서 찾은 아이디어(메모함 kind product-idea), 기획 위저드로 잇는다 */
function ideasCard() {
  const ideas = byType('workbench').filter((w) => w.kind === 'product-idea' && !['promoted', 'archived', 'discarded'].includes(String(w.status).toLowerCase()))
  if (!ideas.length) return ''
  return `<div class="card section"><div class="card-head"><h3>새 제품 아이디어</h3><span class="muted small">GitHub 트렌딩 · Show HN · 경쟁 앱 조사에서</span></div>
    <div class="list">${ideas.slice(0, 5).map((w) => `<div class="list-row"><div class="main"><div class="title">${esc(w.name)}</div><div class="meta">${w.updated_at ? esc(ago(w.updated_at)) : ''}</div></div>
      <button class="btn ghost sm" data-act="memo-edit" data-id="${esc(w.id)}">자세히</button>
      <button class="btn sm" data-act="idea-plan" data-id="${esc(w.id)}">기획 시작</button>
      <button class="btn ghost sm" data-act="inbox-archive" data-id="${esc(w.id)}">넘기기</button></div>`).join('')}</div></div>`
}

async function loadRuns() {
  try {
    state.runs = (await get('/v1/runs')).runs || []
    state.runsError = null
  } catch (e) {
    state.runs = []
    state.runsError = e.message
  }
  // 분리 폴더 (옛 데몬에는 없다)
  state.worktrees = await get('/v1/worktrees').then((r) => r.worktrees || []).catch(() => [])
}

/* 합칠 작업 (새, 2026-12-28)
 * 변경 전 정책: 같은 저장소에서 작업이 돌면 새 작업은 시작하지 못했다.
 * 변경 후 정책: 겹치면 데몬이 분리 폴더에서 시작한다. 그 변경을 원래 브랜치에 넣는 '합치기'와 '버리기'를 작업 보드 위에 둔다.
 *   합치기는 데몬이 뒤에서 커밋·검증까지 하고, 멈추면 이유가 줄에 남는다. 버리기는 확인받는다.
 * 변경 이유: 합치기는 사람이 누를 때만 한다 (사용자 결정 2026-12-28).
 * 영향 범위: 작업 보드 위의 묶음 하나. 분리 폴더가 없으면 보이지 않는다. 데스크탑 작업 보드와 같은 문구를 쓴다. */
function worktreesCard(filter) {
  const list = (state.worktrees || []).filter((w) => !filter || w.product === filter)
  if (!list.length) return ''
  return `<div class="card section"><div class="card-head"><h3>합칠 작업</h3><span class="muted small">${list.length}개 · 분리 폴더에서 한 일은 합쳐야 원래 폴더에 들어갑니다</span></div>
    <div class="list">${list.map((w) => {
    const busy = w.merging || w.working
    const empty = !w.commits && !w.dirty
    const now = w.merging ? '검증하고 합치는 중…' : w.working ? '작업 중 · 끝나면 합칠 수 있습니다' : empty ? '바뀐 것 없음' : [w.commits ? `커밋 ${w.commits}개` : '', w.dirty ? `커밋 전 파일 ${w.dirty}개` : ''].filter(Boolean).join(' · ')
    const data = `data-id="${esc(w.id)}" data-name="${esc(w.title || w.id)}" data-into="${esc(w.into)}"`
    return `<div class="list-row"><div class="main"><div class="title">${esc(w.title || w.id)}</div>
        <div class="meta">${[productName(w.product), now, `${w.branch} → ${w.into}`].filter(Boolean).map(esc).join(' · ')}</div>
        ${w.error ? `<div class="meta down">합치지 못했습니다: ${esc(w.error)}</div>` : ''}</div>
      <button class="btn sm primary" data-act="wt-merge" ${data} ${busy || empty ? 'disabled' : ''}>합치기</button>
      <button class="btn ghost sm danger" data-act="wt-discard" ${data} ${busy ? 'disabled' : ''}>버리기</button></div>`
  }).join('')}</div></div>`
}

let boardTimer = null
function scheduleBoardRefresh() {
  clearTimeout(boardTimer)
  boardTimer = setTimeout(async () => {
    if (!location.hash.startsWith('#/board') || document.getElementById('modal')) return scheduleBoardRefresh()
    await loadRuns()
    const main = $('#main')
    if (main && location.hash.startsWith('#/board')) main.innerHTML = boardPage(location.hash.split('/')[2] || '')
    scheduleBoardRefresh()
  }, 5000)
}

/* 실패를 완료와 구분 (변경, 2026-11-18)
 * 변경 전 정책: 끝난 작업 실행은 정상 완료든 실패든 '끝남' 하나로 보였다.
 * 변경 후 정책: 데몬이 종료 코드로 가려 준 `state` 로 실패를 가리고 '실패 (코드 N)'·'실패 (신호 N)' 로 보인다.
 * 변경 이유: 실패한 작업 실행이 완료처럼 보여 소유자가 실패를 알아챌 수 없었다 (소유자 요청 2026-11-18).
 * 영향 범위: 표시 글자·색뿐. `state` 가 없는 옛 데몬에서는 지금과 똑같이 '끝남'. 문구는 데스크탑 WorkRun.endLabel 과 같다. */
function runEndLabel(r) {
  if (r.state === 'failed') {
    if (r.exit_code !== null && r.exit_code !== undefined) return `실패 (코드 ${r.exit_code})`
    if (r.exit_signal !== null && r.exit_signal !== undefined) return `실패 (신호 ${r.exit_signal})`
    return '실패'
  }
  // 사람이 멈춘 것은 실패와 갈라 보인다 (C2 결정 ⑤)
  if (r.state === 'interrupted') {
    if (r.exit_signal !== null && r.exit_signal !== undefined) return `중단됨 (신호 ${r.exit_signal})`
    return '중단됨'
  }
  return '끝남'
}

/* 실행이 남긴 확인 필요 (새, 2026-11-18, C2)
 * 변경 전 정책: 할 일이 실행 실패로 멈춰도 보드 카드에 아무 표시가 없었다.
 * 변경 후 정책: 데몬이 할 일에 남긴 run_attention 을 사람 말로 바꿔 카드에 붙인다 (데스크탑 XUI.runAttention 과 같은 문구).
 * 변경 이유: 실패·finish 없이 끝난 실행을 소유자가 알아챌 수 있어야 한다 (소유자 승인 2026-11-18).
 * 영향 범위: 표시 글자·색뿐. 필드가 없는 옛 데몬에서는 빈 문자열이라 아무것도 붙지 않는다. */
function runAttention(c) {
  const v = (c && c.fields && c.fields.run_attention) || ''
  if (v === 'failed') return '실행 실패'
  if (v === 'unfinished') return '끝나지 않음'
  if (v === 'retry_spent') return '재시도 소진'
  return ''
}

const runOf = (changeId) => (state.runs || []).find((r) => r.change === changeId)

/* 터미널 종료 안내가 실패를 구분 (변경, 2026-11-18)
 * 변경 전 정책: 작업 실행이 끝나면 정상이든 실패든 '[작업이 끝났습니다]' 만 찍었다.
 * 변경 후 정책: 데몬 exit 이벤트의 종료 코드·신호로 실패를 가려 '[작업이 실패했습니다 (코드 N)]' 로 찍는다.
 * 변경 이유: 터미널만 보는 소유자가 실패를 알아챌 수 없었다 (소유자 요청 2026-11-18, C1).
 * 영향 범위: 작업 터미널의 종료 안내 한 줄. 값을 못 읽거나 옛 데몬이면 지금과 같은 문구. 데스크탑 DaemonTerminal.exitNotice 와 같다. */
function exitNotice(data) {
  let e = null
  try { e = JSON.parse(data) } catch { return '[작업이 끝났습니다]' }
  // 멈춤 신호는 사람이 끝낸 것 — 실패와 갈라 알린다 (C2 결정 ⑤)
  if (e && typeof e.signal === 'number') {
    if ([1, 2, 9, 15].includes(e.signal)) return `[작업이 중단되었습니다 (신호 ${e.signal})]`
    return `[작업이 실패했습니다 (신호 ${e.signal})]`
  }
  if (e && typeof e.code === 'number' && e.code !== 0) return `[작업이 실패했습니다 (코드 ${e.code})]`
  return '[작업이 끝났습니다]'
}

function boardCard(c, st) {
  const r = runOf(c.id)
  const runLabel = r ? (r.exited ? runEndLabel(r) : r.resumed ? '이어서 실행 중' : '실행 중') : ''
  return `<div class="bcard${r && !r.exited ? ' live' : ''}" data-ctx="change" data-id="${esc(c.id)}">
    <div class="title link" data-act="task" data-id="${esc(c.id)}">${esc(c.name)}</div>
    <div class="row small" style="gap:6px;margin-top:6px"><span class="muted ellipsis">${esc(productName(c.product))}</span><span class="spacer"></span>
      ${runAttention(c) ? `<span class="${c.fields.run_attention === 'failed' ? 'down' : 'warn'}">▲ ${runAttention(c)}</span>` : ''}
      ${r?.split ? '<span class="muted" title="다른 작업이 폴더를 쓰고 있어 따로 만든 폴더에서 합니다. 끝나면 위에서 합칩니다">분리 폴더</span>' : ''}
      ${r ? `<span class="${r.exited ? (r.state === 'failed' ? 'down' : 'muted') : 'up'}">● ${runLabel}</span>` : ''}</div>
    ${r?.model ? `<div class="faint small mono ellipsis" style="margin-top:2px">${esc(r.model)}${r.effort ? ` · effort ${esc(r.effort)}` : ''}</div>` : ''}
    ${modifiedLabel(c.updated_at) ? `<div class="faint small" style="margin-top:2px"${stamp(c.updated_at) ? ` title="마지막 수정 ${esc(stamp(c.updated_at))}"` : ''}>${esc(modifiedLabel(c.updated_at))}</div>` : ''}
    <div class="row" style="gap:6px;margin-top:8px">
      ${r ? `<button class="btn sm" data-act="run-open" data-id="${esc(r.id)}" data-name="${esc(c.name)}">터미널</button>` : ''}
      ${(!r || r.exited) && ['PLAN', 'BUILD'].includes(st) && !state.runsError ? `<button class="btn sm" data-act="run-start" data-id="${esc(c.id)}">작업 시작</button>` : ''}
    </div></div>`
}

function boardPage(filter) {
  const ps = (state.portfolio?.products || []).filter((p) => !p.archived)
  const all = byType('changes').filter((c) => (!filter || c.product === filter) && ownerTask(c))
  const running = (state.runs || []).filter((r) => !r.exited)
  const col = ([st, title, color]) => {
    const list = all.filter((c) => c.status === st).sort((a, b) => {
      const ra = runOf(a.id) && !runOf(a.id).exited, rb = runOf(b.id) && !runOf(b.id).exited
      return (rb ? 1 : 0) - (ra ? 1 : 0) || String(b.updated_at || '').localeCompare(String(a.updated_at || ''))
    })
    return `<div class="bcol"><div class="bcol-head"><span class="dot" style="background:${color}"></span><h3>${title}</h3><span class="muted small">${list.length}</span></div>
      <div class="bcol-list">${list.map((c) => boardCard(c, st)).join('') || '<div class="empty small">없음</div>'}</div></div>`
  }
  return `
  <div class="page-head">
    <div class="titles"><h1>작업 보드</h1><div class="subtitle">에이전트 실행 중 ${running.length} · 만드는 중 ${all.filter((c) => c.status === 'BUILD').length} · 리뷰 ${all.filter((c) => c.status === 'REVIEW').length}</div></div>
    <select data-act="board-filter"><option value="">모든 제품</option>${ps.map((p) => `<option value="${esc(p.id)}"${p.id === filter ? ' selected' : ''}>${esc(p.name)}</option>`).join('')}</select>
  </div>
  ${state.runsError ? `<div class="card empty small">작업 터미널을 불러오지 못했습니다 · ${esc(state.runsError)}</div>` : ''}
  ${worktreesCard(filter)}
  <div class="board">${BOARD_COLS.map(col).join('')}</div>`
}

/** 데몬이 띄운 작업 터미널을 창에서 본다 (닫아도 작업은 계속 돈다) */
async function openRunTerminal(id, name) {
  openModal(`<div class="card-head"><h3>${esc(name)}</h3><span class="spacer"></span>
      <button class="btn ghost sm danger" data-act="run-close" data-id="${esc(id)}">끝내기</button>
      <button class="btn ghost sm" data-close>닫기</button></div>
    <div class="small muted" style="margin-bottom:8px">창을 닫아도 작업은 계속 돕니다. 데몬이 다시 떠도 이어서 실행합니다.</div>
    <div class="run-term"></div>`)
  document.querySelector('#modal .modal').classList.add('wide')
  await loadXterm()
  const box = document.querySelector('#modal .run-term')
  if (!box) return
  const term = new window.Terminal({ fontSize: 12, fontFamily: '"SF Mono", Menlo, Monaco, monospace', cursorBlink: true, scrollback: 5000, theme: { background: '#1e1e1e' } })
  const fit = new window.FitAddon.FitAddon()
  term.loadAddon(fit)
  term.open(box)
  const refit = () => { if (box.offsetWidth > 0) { try { fit.fit() } catch {} } }
  refit()
  const ro = new ResizeObserver(refit)
  ro.observe(box)
  let alive = true
  let ctrl = null
  state.onModalClose = () => { alive = false; ctrl?.abort(); ro.disconnect(); term.dispose() }
  let pending = '', sending = false
  const flush = async () => {
    if (sending) return
    sending = true
    while (pending && alive) { const data = pending; pending = ''; await post(`/v1/runs/${enc(id)}/input`, { data }).catch(() => {}) }
    sending = false
  }
  term.onData((d) => { pending += d; flush() })
  let rt
  term.onResize(({ cols, rows }) => { clearTimeout(rt); rt = setTimeout(() => post(`/v1/runs/${enc(id)}/resize`, { cols, rows }).catch(() => {}), 120) })
  post(`/v1/runs/${enc(id)}/resize`, { cols: term.cols, rows: term.rows }).catch(() => {})
  term.focus()
  // 끊기면 다시 붙는다 (데몬이 다시 떠서 실행을 이어 띄우는 동안은 잠깐 없다)
  let missing = 0
  while (alive) {
    ctrl = new AbortController()
    try {
      const res = await fetch(`/v1/runs/${enc(id)}/stream`, { headers: { Authorization: `Bearer ${token}` }, signal: ctrl.signal })
      if (res.status === 404) {
        if (++missing >= 20) { term.write('\r\n\x1b[2m[이 작업 터미널은 닫혔습니다]\x1b[0m\r\n'); return }
      } else if (res.ok) {
        missing = 0
        let first = true, ended = false
        await readSse(res, (ev, data) => {
          if (ev === 'data') {
            if (first) { term.reset(); first = false }
            const bin = atob(data)
            const bytes = new Uint8Array(bin.length)
            for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i)
            term.write(bytes)
          } else if (ev === 'exit') {
            ended = true
            term.write(`\r\n\x1b[2m${exitNotice(data)}\x1b[0m\r\n`)
          }
        }).catch(() => {})
        if (ended) return
      }
    } catch {}
    if (alive) await new Promise((r) => setTimeout(r, 1000))
  }
}

/* 작업 시작 (추가 지침)
 * 변경 전 정책: 시작 창에서 모델·effort 만 골랐고 시작 문장은 늘 `/work <id>` 였다.
 * 변경 후 정책: '추가 지침' 칸을 넣어 `/v1/runs` 의 instruction 으로 보내면 `/work <id> <지침 한 줄>` 로 합쳐 나간다 (데몬·xita cli 와 같은 계약).
 * 변경 이유: 이슈를 골라 바로 작업을 시작할 때 시작 지침을 함께 주기 위해 (소유자 요청 2026-11-12).
 * 영향 범위: 작업 시작 창(작업 보드·할 일·이슈에서 시작). 비우면 예전 동작 그대로다. */
async function startRunDialog(changeId) {
  const c = item('changes', changeId)
  if (!c) return
  const p = (state.portfolio?.products || []).find((x) => x.id === c.product)
  if (!p?.repo_path) throw new ApiError('이 제품에 저장소 폴더가 없어 작업을 시작할 수 없습니다 — 제품 정보에서 저장소를 정하세요')
  const pv = await get('/v1/providers').catch(() => ({ providers: [] }))
  const def = pv.default || {}
  // 공용 선택기 (2026-12-24)
  const opts = modelOptions({ groups: modelGroups(pv), defaultLabel: `기본 모델 (${def.provider ? `${def.provider} · ${def.model || ''}` : '설정 없음'})` })
  openModal(`<form data-act="run-start-go" data-id="${esc(c.id)}" data-product="${esc(c.product)}" data-cwd="${esc(p.repo_path)}">
    <div class="card-head"><h3>작업 시작</h3><button type="button" class="btn ghost sm" data-close>취소</button></div>
    <div class="small muted" style="margin-bottom:12px">${esc(c.name)} · ${esc(p.name)}</div>
    <div class="form-grid">
      <div class="field"><label>모델</label><select name="model">${opts}</select></div>
      <div class="field"><label>Effort</label><select name="effort">${effortOptions()}</select></div>
      <div class="field" style="grid-column:1/-1"><label>추가 지침</label><input name="instruction" placeholder="이번 작업에서 특별히 지킬 것 (선택) — 비우면 기본 지침만 갑니다" autocomplete="off"></div>
    </div>
    <p class="small muted">xita 가 이 할 일을 만드는 중으로 옮기고 저장소 폴더에서 일을 시작합니다. 지원하지 않는 effort 는 한 단계씩 낮춰 씁니다.</p>
    <div class="row"><span class="spacer"></span><button class="btn primary">시작</button></div></form>`)
}

/* 할 일 자동정리 (새, 2026-11-19)
 * 변경 전 정책: 할 일 정리는 보고함 '지금 정리'(자가 관리 한 바퀴 전체) 안에서만, 정해진 섹션 모델로 돌았다.
 * 변경 후 정책: 할 일·보고함 머리에 '자동정리'를 두고, 누르면 모델·effort(기본은 xita 기본값)와 추가 지시를 물어
 *   할 일 정리만 시킨다(POST /v1/portfolio/tidy). 제품 필터가 있으면 그 제품만 정리한다.
 * 변경 이유: 이미 구현·반영되어 처리할 게 없는 할 일을 에이전트에게 정리시키기 (사용자 처리메모 1, 2026-11-19).
 *   xita 데스크탑의 자동정리와 같은 API·같은 문구. 앱 기능 수정은 웹에도 같이 적용한다.
 * 영향 범위: 새 다이얼로그·동작 하나. '지금 정리'(한 바퀴 전체)와 진행 표시(running)는 그대로 공유한다.
 *
 * (변경, 2026-12-09) 묻지 않고 바로 정리
 * 변경 전 정책: 누르면 모델·effort·추가 지침 모달을 띄우고, 제품 필터가 있으면 그 제품만 정리했다.
 * 변경 후 정책: 모달 없이 바로 빈 본문으로 POST /v1/portfolio/tidy (모델·effort 는 xita 기본값, 범위는 모든 제품).
 *   데몬이 먼저 에이전트가 마친 할 일(작업 결과가 있는 리뷰·출시 직전)을 규칙으로 닫고, 남은 열린 할 일만 AI 가 판정한다.
 * 변경 이유: 마친 일은 규칙으로 닫으니 고를 것이 없다 — 버튼 한 번으로 (사용자 결정 2026-12-09). 앱과 같은 동작.
 * 영향 범위: 할 일·보고함·제품 작업 탭 머리의 자동정리 버튼. 진행 표시(running)·끝 알림은 그대로. */
const tidyButton = () => state.autopilot?.running
  ? '<button class="btn sm" disabled><span class="spin"></span>정리 중…</button>'
  : '<button class="btn ghost sm" data-act="tidy" title="에이전트가 마친 할 일을 닫고, 이미 끝났거나 필요 없어진 할 일을 찾아 정리합니다">자동정리</button>'

// ---- 외부 서비스 (GitHub · Linear) ------------------------------------------

function githubCard(p) {
  const g = p.github
  if (!g && !p.github_repo) return ''
  const ci = g?.ci
  const ciColor = !ci ? 'var(--gray)' : ci.conclusion === 'success' ? 'var(--green)' : ci.conclusion === 'failure' ? 'var(--red)' : 'var(--orange)'
  const ciLabel = !ci ? '' : ci.conclusion === 'success' ? '통과' : ci.conclusion === 'failure' ? '실패' : ci.status === 'completed' ? (ci.conclusion || '끝남') : '진행 중'
  return `<div class="card"><div class="card-head"><h3>GitHub</h3>
      ${g?.url ? `<a class="btn ghost sm" href="${esc(g.url)}" target="_blank" rel="noopener">${esc(g.repo || p.github_repo)}</a>` : `<span class="muted small">${esc(p.github_repo || '')}</span>`}</div>
    ${g && !g.error ? `<dl class="kv">
      <dt>열린 이슈</dt><dd>${int(g.open_issues)}</dd>
      <dt>열린 PR</dt><dd>${int(g.open_prs)}</dd>
      <dt>최신 릴리스</dt><dd>${g.release ? `<a href="${esc(g.release.url)}" target="_blank" rel="noopener">${esc(g.release.tag || g.release.name)}</a> <span class="muted small">${esc(g.release.date || '')}</span>` : '—'}</dd>
      <dt>CI</dt><dd>${ci ? `<span class="chip" style="--c:${ciColor}">${esc(ciLabel)}</span> <a class="small" href="${esc(ci.url)}" target="_blank" rel="noopener">${esc(ci.name || '')}</a>` : '—'}</dd>
    </dl>` : `<div class="empty">${g?.error ? esc(g.error) : '아직 수집 전입니다.'}${g?.error && /연결/.test(g.error) ? ' · <a href="#/settings">설정</a>' : ''}</div>`}
    <div class="row" style="margin-top:12px"><span class="spacer"></span>
      <button class="btn ghost sm" data-act="gh-status" data-product="${esc(p.id)}">PR·Actions</button>
      <button class="btn sm" data-act="issues" data-service="github" data-product="${esc(p.id)}">이슈 가져오기</button></div>
  </div>`
}

/* GitHub PR·Actions 상세 (추가)
 * 변경 전 정책: GitHub 카드는 수집 요약(열린 PR 개수·기본 브랜치 마지막 CI 1건)만 보여 줬다.
 * 변경 후 정책: 'PR·Actions' 로 열린 PR(초안·브랜치·작성자·head 커밋의 CI 상태)과 Actions 실행 목록을 요청 때 바로 읽어 보여 준다
 *   (GET /v1/integrations/github/status). xita 데스크탑의 같은 시트와 같은 데이터다.
 * 변경 이유: PR·액션·CI 상황을 웹에서도 확인하기 위해 (소유자 요청 2026-11-12).
 * 영향 범위: 새 모달만. 수집 요약·카드는 그대로다. */
const CHECKS_LABEL = { success: ['통과', 'var(--green)'], failure: ['실패', 'var(--red)'], error: ['실패', 'var(--red)'], pending: ['검사 중', 'var(--orange)'] }

function ghStatusModal(v, product) {
  const link = (url, label) => (url ? `<a href="${esc(url)}" target="_blank" rel="noopener">${esc(label)}</a>` : esc(label))
  const prRow = (p) => {
    const [cl, cc] = CHECKS_LABEL[p.checks?.state] || ['검사 없음', 'var(--gray)']
    return `<div class="list-row"><span class="chip" style="--c:${cc}">${esc(cl)}</span><div class="main">
      <div class="title">${p.draft ? '<span class="chip" style="--c:var(--gray)">초안</span> ' : ''}${link(p.url, p.key)} ${esc(p.title)}</div>
      <div class="meta">${[p.branch, p.author, p.updated_at, p.checks ? `검사 ${int(p.checks.count)}개` : ''].filter(Boolean).map(esc).join(' · ')}</div></div></div>`
  }
  const runRow = (r) => {
    const running = r.status && r.status !== 'completed'
    const [rl, rc] = running ? ['도는 중', 'var(--orange)'] : r.conclusion === 'success' ? ['통과', 'var(--green)'] : r.conclusion === 'failure' ? ['실패', 'var(--red)'] : [r.conclusion || '—', 'var(--gray)']
    return `<div class="list-row"><span class="chip" style="--c:${rc}">${esc(rl)}</span><div class="main">
      <div class="title">${link(r.url, r.name)}</div>
      <div class="meta">${[r.branch, r.sha, r.actor, r.date].filter(Boolean).map(esc).join(' · ')}</div></div></div>`
  }
  openModal(`
    <div class="card-head"><h3>GitHub · PR · Actions</h3>
      <button type="button" class="btn ghost sm" data-act="gh-status" data-product="${esc(product)}">다시 읽기</button>
      <button class="btn ghost sm" data-close>닫기</button></div>
    <div class="small muted" style="margin:0 0 8px">${esc(v.target || '')}</div>
    <div class="section-head" style="margin-top:4px"><h4>열린 PR · ${int(v.prs?.length)}</h4></div>
    <div class="list modal-list">${(v.prs || []).map(prRow).join('') || '<div class="empty small">열린 PR 이 없습니다.</div>'}</div>
    <div class="section-head" style="margin-top:14px"><h4>Actions 실행</h4></div>
    <div class="list modal-list">${(v.runs || []).map(runRow).join('') || '<div class="empty small">Actions 실행 기록이 없습니다.</div>'}</div>`)
}

async function showGithubStatus(product) {
  openModal(`<div class="loading">PR·Actions 를 읽는 중…</div>`)
  let v
  try {
    v = await get(`/v1/integrations/github/status?product=${enc(product)}`)
  } catch (e) {
    closeModal()
    throw e
  }
  ghStatusModal(v, product)
}

function linearCard(p) {
  const l = p.linear
  if (!l) return ''
  return `<div class="card"><div class="card-head"><h3>Linear</h3><span class="muted small">${esc(l.project || '')}</span></div>
    ${l.error ? `<div class="empty">${esc(l.error)}</div>` : `<dl class="kv"><dt>열린 이슈</dt><dd>${int(l.open)}</dd><dt>진행 중</dt><dd>${int(l.in_progress)}</dd></dl>`}
    <div class="row" style="margin-top:12px"><span class="spacer"></span><button class="btn sm" data-act="issues" data-service="linear" data-product="${esc(p.id)}">이슈 가져오기</button></div>
  </div>`
}

function openModal(html) {
  closeModal()
  const m = document.createElement('div')
  m.className = 'modal-bg'
  m.id = 'modal'
  m.innerHTML = `<div class="modal" role="dialog">${html}</div>`
  m.addEventListener('click', (e) => { if (e.target === m || e.target.closest('[data-close]')) closeModal() })
  document.body.appendChild(m)
}
function closeModal() {
  document.getElementById('modal')?.remove()
  const stop = state.onModalClose
  state.onModalClose = null
  if (stop) stop()
}

/* 이슈에서 바로 작업 시작 (추가)
 * 변경 전 정책: 이슈는 '가져오기'로 아이디어 할 일을 만드는 것만 됐다. 작업 시작은 만들어진 할 일에서 다시 눌러야 했다.
 * 변경 후 정책: 이슈마다 '가져와서 시작' — 아직 가져오지 않았으면 할 일을 만들고 바로 시작 창을 열고, 이미 가져온 것이면
 *   그 할 일(응답의 change id)로 시작 창을 연다. 시작 창에서 모델·effort·추가 지침을 고른다 (xita 데스크탑과 같은 흐름).
 * 변경 이유: 이슈를 골라 바로 작업으로 시작하기 위해 (소유자 요청 2026-11-12).
 * 영향 범위: 이슈 창의 행. '가져오기' 단추는 그대로다. */
async function showIssues(service, product) {
  openModal(`<div class="loading">이슈를 불러오는 중…</div>`)
  let r
  try {
    r = await get(`/v1/integrations/${enc(service)}/issues?product=${enc(product)}`)
  } catch (e) {
    closeModal()
    throw e
  }
  state.issueList = { service, product, issues: r.issues || [] }
  const name = service === 'github' ? 'GitHub' : 'Linear'
  openModal(`
    <div class="card-head"><h3>${name} 이슈 · ${esc(r.target || '')}</h3><button class="btn ghost sm" data-close>닫기</button></div>
    <p class="small muted" style="margin:0 0 12px">고른 이슈를 ${esc(productName(product))}의 아이디어(할 일)로 가져오거나, '시작'으로 바로 작업에 들어갑니다.</p>
    <div class="list modal-list">${(r.issues || []).map((i, n) => `
      <div class="list-row"><div class="main"><div class="title"><a href="${esc(i.url)}" target="_blank" rel="noopener">${esc(i.key)}</a> ${esc(i.title)}</div>
        <div class="meta">${[i.state, ...(i.labels || []), i.created_at].filter(Boolean).map(esc).join(' · ')}</div></div>
        ${i.imported ? '<span class="chip" style="--c:var(--gray)">가져옴</span>' : `<button class="btn ghost sm" data-act="issue-import" data-n="${n}">가져오기</button>`}
        <button class="btn sm${i.imported ? ' ghost' : ''}" data-act="issue-start" data-n="${n}">${i.imported ? '이어서 시작' : '가져와서 시작'}</button>
      </div>`).join('') || '<div class="empty">열린 이슈가 없습니다.</div>'}</div>`)
}

async function importIssue(n, btn) {
  const L = state.issueList
  const i = L?.issues?.[n]
  if (!i) return
  const intent = [i.url, (i.body || '').trim()].filter(Boolean).join('\n\n').slice(0, 800)
  await createChange(L.product, `${i.key} ${i.title}`.trim(), 'IDEA', { source_url: i.url, intent })
  i.imported = true
  if (btn) btn.outerHTML = '<span class="chip" style="--c:var(--gray)">가져옴</span>'
  toast(`'${i.title}' 를 가져왔습니다`, 'ok', { href: `#/tasks/${enc(L.product)}`, label: '할 일 보기' })
  await loadWorkspace()
}

/// 이슈 하나를 작업으로 시작한다. 가져온 것이면 그 할 일로, 아니면 만들어서 시작 창을 연다 (할 일 id 를 돌려준다)
async function startIssue(n) {
  const L = state.issueList
  const i = L?.issues?.[n]
  if (!i) return
  let id = null
  if (i.imported) {
    id = i.change || null
    if (!id || !item('changes', id)) throw new ApiError('이미 가져온 이슈인데 할 일을 찾지 못했습니다 — 할 일 화면에서 직접 시작하세요')
  } else {
    const intent = [i.url, (i.body || '').trim()].filter(Boolean).join('\n\n').slice(0, 800)
    id = await createChange(L.product, `${i.key} ${i.title}`.trim(), 'IDEA', { source_url: i.url, intent })
    i.imported = true
    i.change = id
    await loadWorkspace()
  }
  return id
}

// ---- 출시 -------------------------------------------------------------------

const RELEASE_STATES = ['PLANNED', 'PREPARING', 'READY', 'SUBMITTED', 'RELEASED', 'ROLLED_BACK']

async function releasesTab(id, p) {
  const rels = byType('releases').filter((r) => r.product === id).sort((a, b) => b.revision - a.revision)
  const docs = await Promise.all(rels.map((r) => docFields('release', r.id)))
  return `
  <div class="card">
    <div class="card-head"><h3>새 출시</h3></div>
    <form class="row wrap" data-act="new-release" data-product="${esc(id)}" style="gap:8px">
      <input name="name" placeholder="버전 (예: 1.6.0)" style="width:160px" autocomplete="off">
      <input name="notes" placeholder="한 줄 설명 (선택)" style="flex:1;min-width:200px" autocomplete="off">
      <button class="btn primary">만들기</button>
    </form>
  </div>
  <div class="section">
    <div class="section-head"><h2>출시 기록</h2><span class="muted small">${rels.length}개</span></div>
    <div class="card">${rels.length ? `<div class="list">${rels.map((r, i) => {
      const f = docs[i].fields
      const date = (f.released_at || f.target_date || '').slice(0, 10)
      const ids = (f.change_ids || '').split(';').filter((x) => x && x !== 'null')
      const n = ids.length
      const shipped = ids.filter((x) => item('changes', x)?.status === 'SHIPPED').length
      return `<div class="list-row"><div class="main"><div class="title">${esc(f.version_label || r.name)}</div>
        <div class="meta">${[date, f.notes, n ? `할 일 ${shipped}/${n} 완료${shipped === n ? ' · 출시 가능' : ''}` : ''].filter(Boolean).map(esc).join(' · ') || '&nbsp;'}</div></div>
        <button class="btn ghost sm" data-act="release-add-change" data-id="${esc(r.id)}">할 일 넣기</button>
        <select data-act="release-status" data-id="${esc(r.id)}">${RELEASE_STATES.map((s) => `<option value="${s}"${s === r.status ? ' selected' : ''}>${term(s)}</option>`).join('')}</select></div>`
    }).join('')}</div>` : '<div class="empty">아직 출시 기록이 없습니다.</div>'}</div>
  </div>
  ${await readinessCard(id, p)}`
}

async function setReleaseStatus(rid, status) {
  const r = item('releases', rid)
  if (!r) return
  const f = (await docFields('release', rid)).fields
  const fields = { status }
  if (status === 'RELEASED' && !f.released_at) fields.released_at = new Date().toISOString()
  await applyOp('release', rid, 'update_field', fields, r.revision)
  if (status === 'RELEASED') {
    const p = item('products', r.product)
    if (p) await applyOp('product', r.product, 'update_field', { version: f.version_label || r.name, current_release_id: rid }, p.revision)
  }
  toast(`${f.version_label || r.name} → ${term(status)}`, 'ok')
  await reloadAndRender()
}

// ---- 기록 -------------------------------------------------------------------

async function recordsTab(id) {
  const decs = byType('decisions').filter((d) => d.product === id)
  const ins = byType('insights').filter((d) => d.product === id)
  const [decDocs, insDocs, ev] = await Promise.all([
    Promise.all(decs.slice(0, 20).map((d) => docFields('decision', d.id))),
    Promise.all(ins.slice(0, 20).map((d) => docFields('insight', d.id))),
    get(`/v1/events?product=${enc(id)}&limit=30`).catch(() => ({ events: [] })),
  ])
  const events = ev.events || []
  return `
  <div class="grid-2">
    <div class="card"><div class="card-head"><h3>결정</h3><span class="muted small">${decs.length}</span></div>
      <form class="stack" data-act="new-decision" data-product="${esc(id)}" style="margin-bottom:12px">
        <input name="title" placeholder="무엇을 정했나 (제목)" autocomplete="off">
        <div class="row"><input name="decision" placeholder="결정 내용과 이유" style="flex:1" autocomplete="off"><button class="btn">기록</button></div>
      </form>
      ${decs.length ? `<div class="list">${decs.slice(0, 20).map((d, i) => {
        const f = decDocs[i].fields
        return `<div class="list-row"><div class="main"><div class="title" ${d.status === 'SUPERSEDED' ? 'style="text-decoration:line-through;color:var(--text-3)"' : ''}>${esc(f.title || d.name)}</div>
          <div class="meta">${esc(f.decision || '')}${f.reason ? ` — ${esc(f.reason)}` : ''}</div></div>${d.status === 'SUPERSEDED' ? chip('SUPERSEDED') : `<button class="btn ghost sm" data-act="decision-supersede" data-id="${esc(d.id)}" title="새 결정으로 대체됨 표시">대체</button>`}</div>`
      }).join('')}</div>` : '<div class="empty">기록된 결정이 없습니다.</div>'}
    </div>
    <div class="card"><div class="card-head"><h3>인사이트</h3><span class="muted small">${ins.length}</span></div>
      <form class="stack" data-act="insight-add" data-product="${esc(id)}" style="margin-bottom:12px">
        <div class="row"><input name="title" placeholder="무엇을 봤나·알았나 (제목)" style="flex:1" autocomplete="off"><select name="kind">${Object.entries(INSIGHT_KIND).map(([k, l]) => `<option value="${k}">${l}</option>`).join('')}</select></div>
        <div class="row"><input name="content" placeholder="내용 (선택)" style="flex:1" autocomplete="off"><button class="btn">기록</button></div>
      </form>
      ${ins.length ? `<div class="list">${ins.slice(0, 20).map((d, i) => {
        const doc = insDocs[i]
        const line = (doc.body || '').split('\n').find((l) => l.trim() && !l.startsWith('#')) || ''
        return `<div class="list-row"><div class="main"><div class="title">${esc(d.name)}</div><div class="meta">${esc(INSIGHT_KIND[String(doc.fields.kind || '').toUpperCase()] || '')}${line ? ` · ${esc(line.slice(0, 80))}` : ''}</div></div>${chip(d.status)}</div>`
      }).join('')}</div>` : '<div class="empty">관찰·가설이 아직 없습니다. xita 에게 말로 남기면 여기 쌓입니다.</div>'}
    </div>
  </div>
  <div class="card section"><div class="card-head"><h3>최근 활동</h3><a class="btn sm" href="#/activity/commits/${enc(id)}">커밋 보기</a></div>
    ${events.length ? `<div class="list">${events.map((e) => `<div class="list-row"><div class="main"><div class="title">${esc(e.title || EVENT_LABEL[e.event_type || e.eventType] || e.event_type || '')}</div>
      <div class="meta">${esc(EVENT_LABEL[e.event_type || e.eventType] || '')}</div></div><span class="faint small">${esc(ago(e.ts) || '')}</span></div>`).join('')}</div>` : '<div class="empty">기록된 활동이 없습니다.</div>'}
  </div>`
}

// ---- 정보 -------------------------------------------------------------------

const PROD_STATUS = [['PRODUCTION', '운영 중'], ['BETA', '베타'], ['DEVELOPMENT', '개발 중'], ['MAINTENANCE', '관리 모드'], ['RETIRED', '은퇴']]

async function infoTab(id, p) {
  const f = (await docFields('product', id)).fields
  const val = (k) => esc(f[k] && f[k] !== 'null' ? String(f[k]).replace(/^['"]|['"]$/g, '') : '')
  const opt = (list, cur) => list.map(([k, l]) => `<option value="${k}"${k === cur ? ' selected' : ''}>${l}</option>`).join('')
  const curType = (f.app_type || '').toUpperCase()
  // 지금 있는 묶음 이름들 (제품 문서의 portfolio)
  const docs = await Promise.all(byType('products').map((x) => docFields('product', x.id).then((d) => d.fields).catch(() => ({}))))
  const groups = [...new Set(docs.map((d) => String(d.portfolio || '').replace(/^['"]|['"]$/g, '').trim()).filter((g) => g && g !== 'null'))].sort()
  return `
  <form class="card" data-act="save-info" data-product="${esc(id)}">
    <div class="card-head"><h3>제품 정보</h3></div>
    <div class="form-grid">
      <div class="field"><label>이름</label><input name="name" value="${val('name')}"></div>
      <div class="field"><label>종류</label><select name="app_type"><option value="">${p?.app_type && p.app_type_source === 'detected' ? `자동 (${esc(appTypeLabel(p.app_type))})` : '자동'}</option>${opt(APP_TYPES, curType)}</select></div>
      <div class="field"><label>운영 상태</label><select name="production_status">${opt(PROD_STATUS, String(f.production_status || '').toUpperCase())}</select></div>
      <div class="field"><label>수익 모델</label><input name="monetization" value="${val('monetization')}" placeholder="무료+광고 · 유료 · 구독"></div>
      <div class="field"><label>묶음</label><input name="portfolio" list="portfolio-groups" value="${val('portfolio')}" placeholder="직접 적거나 목록에서 고르기" autocomplete="off">
        <datalist id="portfolio-groups">${groups.map((g) => `<option value="${esc(g)}">`).join('')}</datalist>
        ${groups.length ? `<div class="row wrap small" style="gap:6px;margin-top:6px">${groups.map((g) => `<button type="button" class="btn ghost sm" data-act="pick-group" data-group="${esc(g)}">${esc(g)}</button>`).join('')}</div>` : ''}</div>
      <div class="field"><label>Android 패키지명</label><input name="package" value="${val('package')}" placeholder="${esc(p?.package && !f.package ? p.package : 'com.example.app')}"></div>
      <div class="field"><label>Apple 번들 ID</label><input name="bundle_id" value="${val('bundle_id')}" placeholder="com.example.app"></div>
      <div class="field"><label>AdMob 앱 ID</label><input name="admob_app_id" value="${val('admob_app_id')}" placeholder="${esc(p?.admob_app_id && !f.admob_app_id ? p.admob_app_id : 'ca-app-pub-…~…')}"></div>
      <div class="field"><label>서비스 주소</label><input name="web_url" value="${val('web_url')}" placeholder="https://"></div>
      <div class="field"><label>GitHub 저장소</label><input name="github_repo" value="${val('github_repo')}" placeholder="${esc(p?.github_repo && !f.github_repo ? `자동: ${p.github_repo}` : 'owner/repo')}"></div>
      <div class="field"><label>Linear 프로젝트</label><input name="linear_project" value="${val('linear_project')}" placeholder="${esc(p?.linear?.project && !f.linear_project ? p.linear.project : '이름·id·주소 모두 가능 · 비우면 제품 이름과 같은 프로젝트')}"></div>
      <div class="field" style="grid-column:1/-1"><label>저장소 폴더</label><input name="repo_path" value="${val('repo_path')}" placeholder="/Users/…/my-app">
        ${p?.repo_path && !p.repo_exists ? '<span class="small down">이 폴더를 찾을 수 없습니다</span>' : ''}
        <span class="small faint">앱·웹·CLI 가 한 저장소(모노레포)나 한 폴더 아래 여러 저장소에 있으면 맨 위 폴더를 고르세요. 앱 단위(구성)를 찾아 각각 버전·스토어·미배포를 봅니다.</span>
        ${isMulti(p) ? `<div class="comp-list">${p.components.map((c, i) => `<div class="row small">${icon(c.app_type || 'OTHER')}<b>${esc(c.name)}</b><span class="muted">${esc(appTypeLabel(c.app_type))}</span>${c.package || c.bundle_id ? `<span class="faint">${esc(c.package || c.bundle_id)}</span>` : ''}${i === 0 ? '<span class="chip" style="--c:var(--accent)">대표</span>' : ''}</div>`).join('')}</div>` : ''}</div>
    </div>
    <p class="small faint" style="margin:14px 0 0">비워 둔 패키지명·광고 ID·GitHub 저장소는 저장소 폴더에서 읽어 옵니다.</p>
    <div class="row" style="margin-top:16px;gap:8px">
      <button type="button" class="btn ghost sm" data-act="product-archive" data-id="${esc(id)}" data-on="${unq(f.archived) === 'true' ? '0' : '1'}">${unq(f.archived) === 'true' ? '보관 풀기' : '보관 (목록에서 내림)'}</button>
      <button type="button" class="btn ghost sm danger" data-act="product-delete" data-id="${esc(id)}">제품 삭제…</button>
      <span class="spacer"></span><button class="btn primary">저장</button></div>
  </form>`
}

async function saveInfo(form) {
  const id = form.dataset.product
  const p = item('products', id)
  if (!p) throw new ApiError('제품을 찾을 수 없습니다')
  const before = (await docFields('product', id)).fields
  const fd = new FormData(form)
  const fields = {}
  for (const [k, v] of fd.entries()) {
    const nv = String(v).trim()
    const ov = before[k] && before[k] !== 'null' ? String(before[k]).replace(/^['"]|['"]$/g, '') : ''
    if (nv !== ov) fields[k] = nv
  }
  if (!Object.keys(fields).length) return toast('바뀐 것이 없습니다', 'ok')
  await applyOp('product', id, 'update_field', fields, p.revision)
  toast('저장했습니다', 'ok')
  await reloadAndRender(true)
}

// ---- 검색·활동 ----------------------------------------------------------------

const SEARCH_KIND = { product: '제품', change: '할 일', decision: '결정', artifact: '문서', workbench: '메모', insight: '인사이트', release: '출시', capability: '기능', milestone: '마일스톤', reference: '참고 자료' }

function searchHref(h) {
  if (h.kind === 'product') return `#/p/${enc(h.id)}`
  if (h.kind === 'workbench') return '#/inbox'
  if (h.kind === 'artifact' && h.portfolio) return `#/docs/${enc(h.id)}`
  if (!h.product) return '#/docs'
  const tab = { change: 'work', milestone: 'work', release: 'releases' }[h.kind] || 'records'
  return `#/p/${enc(h.product)}/${tab}`
}

/* 검색
 * 변경 전 정책: xita 웹에 문서 내용 검색이 없었다.
 * 변경 후 정책: 제목·본문을 찾아 처음 50건을 보여 주고, 결과를 누르면 그 항목이 있는 화면으로 간다.
 * 변경 이유: 옛 웹 콘솔 검색 이식 (소유자 지시 2026-11-06).
 * 영향 범위: 새 화면 하나. 읽기 전용. */
async function searchPage(q) {
  const hits = q ? (await get(`/v1/portfolio/search?q=${enc(q)}`)).hits || [] : []
  const rows = hits.map((h) => `<a class="row" style="padding:8px 0;border-bottom:1px solid var(--border);align-items:flex-start" href="${searchHref(h)}">
    <span style="flex:1;min-width:0"><span class="ellipsis" style="display:block">${esc(h.name)}</span>${h.snippet ? `<span class="small muted" style="display:block">${esc(h.snippet)}</span>` : ''}</span>
    <span class="small muted">${esc(SEARCH_KIND[h.kind] || h.kind)}${h.product ? ` · ${esc(productName(h.product))}` : ''}</span></a>`).join('')
  return `<div class="page-head"><div class="titles"><h1>검색</h1><div class="subtitle">제품·할 일·결정·문서·메모의 제목과 본문을 찾습니다.</div></div></div>
    <form class="card quick-add" data-act="search-go" style="padding:10px 16px;margin-bottom:12px"><input name="q" value="${esc(q)}" placeholder="찾을 말 — Enter" autocomplete="off"></form>
    ${q ? `<div class="card section">${rows || '<div class="empty">찾지 못했습니다.</div>'}${hits.length >= 50 ? '<div class="small faint" style="margin-top:8px">처음 50건만 보여 줍니다.</div>' : ''}</div>` : ''}`
}

/* 활동
 * 변경 전 정책: xita 웹은 제품별 최근 활동, 미배포 커밋, 채팅 Git 패널의 저장소별 최근 커밋 15개를 보여 줬다. 전 제품을 묶은 커밋·타임라인과 전체 동기화는 없었다.
 * 변경 후 정책: '활동' 화면에서 커밋과 타임라인을 제품별로 걸러 보고, 전체 동기화(확인 후 git pull --ff-only + 수집)를 돌린다.
 * 변경 이유: 옛 웹 콘솔 활동 화면과 planner 대시보드의 변경내역·동기화 이식 (소유자 지시 2026-11-06).
 * 영향 범위: 새 화면 하나. 동기화는 같은 맥에서만 되고 앱 저장소의 현재 브랜치를 빨리 감는다. */
async function activityPage(tab, product) {
  const t = tab === 'timeline' ? 'timeline' : 'commits'
  const ps = (state.portfolio?.products || []).filter((p) => !p.archived)
  const r = t === 'commits' ? await get(`/v1/portfolio/changelog${product ? `?product=${enc(product)}` : ''}`) : null
  const job = r?.sync_job
  if (job?.status === 'running') pollDeploy(job.id)
  const head = `<div class="page-head"><div class="titles"><h1>활동</h1><div class="subtitle">저장소 커밋과 xita 기록을 한 곳에서 봅니다.</div></div>
      <button class="btn" data-act="sync-all"${job?.status === 'running' ? ' disabled' : ''}>전체 동기화</button></div>
    <div class="row wrap" style="gap:10px;margin-bottom:12px">
      <div class="segmented">${[['commits', '커밋'], ['timeline', '타임라인']].map(([k, l]) => `<button class="${k === t ? 'on' : ''}" data-go="#/activity/${k}${product ? `/${enc(product)}` : ''}">${l}</button>`).join('')}</div>
      <select data-act="activity-product" data-tab="${t}" aria-label="제품"><option value="">모든 제품</option>${ps.map((p) => `<option value="${esc(p.id)}"${p.id === product ? ' selected' : ''}>${esc(p.name)}</option>`).join('')}</select>
    </div>${job ? jobBox(job) : ''}`
  if (t === 'timeline') {
    const events = (await get(`/v1/events?limit=100${product ? `&product=${enc(product)}` : ''}`)).events || []
    return `${head}<div class="card section">${events.length ? `<div class="list">${events.map((e) => `<div class="list-row"><div class="main"><div class="title">${esc(e.title || EVENT_LABEL[e.event_type || e.eventType] || e.event_type || e.eventType || '')}</div>
      <div class="meta">${esc(EVENT_LABEL[e.event_type || e.eventType] || '')}${e.product && !product ? ` · ${esc(productName(e.product))}` : ''}</div></div><span class="faint small">${esc(ago(e.ts) || '')}</span></div>`).join('')}</div>` : '<div class="empty">아직 기록이 없습니다.</div>'}</div>`
  }
  /* 활동 날짜별 프로젝트 묶기 (변경)
   * 변경 전 정책: 날짜별 카드 안에 전 제품 커밋을 프로젝트 구분 없이 시각 역순으로 한 줄씩 나열했다.
   * 변경 후 정책: 모든 제품 보기에서는 날짜 안에서 프로젝트별로 한 번 더 묶어 프로젝트 이름·건수 아래에 커밋을 표시한다.
   *   특정 제품 필터가 켜져 있으면 기존처럼 날짜 아래 바로 커밋을 나열한다.
   * 변경 이유: 여러 프로젝트 커밋이 섞인 날짜별 활동에서 프로젝트별 변경 흐름을 한눈에 파악하기 쉽게 개선.
   * 영향 범위: xita 웹 활동 화면 커밋 탭(`activityPage`). */
  const days = new Map()
  for (const e of r.entries || []) days.set(e.date, [...(days.get(e.date) || []), e])
  const commitRow = (c) => `<div class="commit"><code>${esc(c.hash)}</code><span class="ellipsis" style="flex:1">${esc(c.title)}</span><span class="faint small">${esc(String(c.when || '').slice(11))}</span></div>`
  const body = [...days].map(([date, list]) => {
    let inner
    if (product) {
      inner = list.map(commitRow).join('')
    } else {
      const groups = new Map()
      for (const c of list) {
        const key = c.product || c.app || ''
        if (!groups.has(key)) groups.set(key, { product: c.product, app: c.app || c.product || '', rows: [] })
        groups.get(key).rows.push(c)
      }
      inner = [...groups.values()].map((g) => `<div class="commit-group"><div class="commit-group-head">${g.product ? `<a href="#/p/${enc(g.product)}">${esc(g.app)}</a>` : `<span>${esc(g.app)}</span>`}<span class="faint small">${g.rows.length}건</span></div>${g.rows.map(commitRow).join('')}</div>`).join('')
    }
    return `<div class="card section"><div class="card-head"><h3>${esc(date)}</h3><span class="faint small">${list.length}건</span></div>${inner}</div>`
  }).join('')
  return `${head}${body || '<div class="card empty">커밋이 없습니다.</div>'}`
}

// ---- 수익 -------------------------------------------------------------------

const revenueTabs = (days, tab) => `<div class="row" style="gap:10px">
    <div class="segmented">${[['ads', '광고'], ['sales', '판매']].map(([k, l]) => `<button class="${k === tab ? 'on' : ''}" data-go="#/revenue/${days}/${k}">${l}</button>`).join('')}</div>
    <div class="segmented">${[7, 30, 90].map((d) => `<button class="${d === days ? 'on' : ''}" data-go="#/revenue/${d}/${tab}">${d}일</button>`).join('')}</div></div>`

async function revenuePage(days, tab = 'ads') {
  if (![7, 30, 90].includes(days)) days = 30
  if (tab === 'sales') return salesPage(days)
  let r
  try {
    r = await get(`/v1/portfolio/revenue?days=${days}`)
  } catch (e) {
    return `<div class="page-head"><div class="titles"><h1>수익</h1></div>${revenueTabs(days, 'ads')}</div><div class="card empty">${esc(e.message)} · <a href="#/settings">연결 설정</a></div>`
  }
  const apps = (r.apps || []).sort((a, b) => b.earnings - a.earnings)
  const half = Math.floor((r.daily || []).length / 2)
  const daily = r.daily || []
  const recent = daily.slice(half).reduce((n, d) => n + d.earnings, 0)
  const prev = daily.slice(0, half).reduce((n, d) => n + d.earnings, 0)
  const ecpm = r.total?.impressions ? (r.total.earnings / r.total.impressions) * 1000 : null
  return `
  <div class="page-head">
    <div class="titles"><h1>수익</h1><div class="subtitle">광고 수익 · ${esc(r.currency || 'USD')}${r.updated_at ? ` · ${esc(ago(r.updated_at))} 갱신` : ''}</div></div>
    ${revenueTabs(days, 'ads')}
  </div>
  <div class="kpis">
    ${kpi(`${days}일 합계`, usd(r.total?.earnings), daily.length >= 2 ? `${miniDelta(recent, prev) || '<span class="muted">변화 없음</span>'} <span class="muted">앞뒤 절반 비교</span>` : '')}
    ${kpi('노출', int(r.total?.impressions), '')}
    ${kpi('1,000회 노출당', ecpm == null ? '—' : usd(ecpm), '<span class="muted">eCPM</span>')}
    ${kpi('수익 난 앱', `${apps.filter((a) => a.earnings > 0).length}`, `<span class="muted">전체 ${apps.length}개 중</span>`)}
  </div>
  <div class="card section"><div class="card-head"><h3>하루 수익</h3></div>
    ${daily.length ? barChart(daily.map((d) => ({ date: d.date, value: d.earnings })), { height: 200 }) : '<div class="empty">기록이 없습니다.</div>'}</div>
  <div class="card section"><div class="card-head"><h3>앱별</h3></div>
    ${apps.length ? `<table><thead><tr><th>앱</th><th class="num">수익</th><th class="num">노출</th><th class="num">eCPM</th><th class="num">추이</th></tr></thead><tbody>
    ${apps.map((a) => `<tr><td>${a.product ? `<a href="#/p/${enc(a.product)}">${esc(a.label)}</a>` : esc(a.label)}</td><td class="num">${usd(a.earnings)}</td><td class="num">${int(a.impressions)}</td>
      <td class="num">${a.impressions ? usd((a.earnings / a.impressions) * 1000) : '—'}</td><td class="num">${sparkline(a.daily, 96, 24)}</td></tr>`).join('')}
    </tbody></table>` : '<div class="empty">이 기간에 수익 기록이 없습니다.</div>'}</div>`
}

// ---- 판매 수익 ---------------------------------------------------------------

function money(v, cur) {
  if (v == null) return '—'
  try { return new Intl.NumberFormat('ko-KR', { style: 'currency', currency: cur, maximumFractionDigits: cur === 'KRW' || cur === 'JPY' ? 0 : 2 }).format(v) }
  catch { return `${Number(v).toLocaleString('ko-KR')} ${cur}` }
}

async function salesPage(days) {
  let r
  try {
    r = await get(`/v1/portfolio/sales?days=${days}`)
  } catch (e) {
    return `<div class="page-head"><div class="titles"><h1>수익</h1></div>${revenueTabs(days, 'sales')}</div><div class="card empty">${esc(e.message)}</div>`
  }
  const curs = r.currencies || []
  if (!curs.some((c) => c.currency === state.salesCur)) state.salesCur = curs[0]?.currency || 'KRW'
  const cur = curs.find((c) => c.currency === state.salesCur)
  const dates = r.dates || []
  const products = (r.products || []).filter((p) => p.currency === state.salesCur)
  const ps = (state.portfolio?.products || []).filter((p) => !p.archived)
  const today = new Date().toISOString().slice(0, 10)
  const tick = (v) => money(v, state.salesCur)
  return `
  <div class="page-head">
    <div class="titles"><h1>수익</h1><div class="subtitle">판매 수익 · Play 판매 보고서 + 직접 적은 판매${r.updated_at ? ` · Play ${esc(ago(r.updated_at))} 갱신` : ''}</div></div>
    ${revenueTabs(days, 'sales')}
  </div>
  ${!r.connected ? `<div class="card" style="margin-bottom:16px"><b>Play 판매 보고서가 연결되지 않았습니다</b>
    <div class="small muted" style="margin-top:4px">Play Console › 보고서 다운로드 › 재무에서 Cloud Storage URI 를 복사해 <a href="#/settings">설정</a>의 ‘판매 보고서 버킷’에 붙여 넣으면 매일 모읍니다. 그 전에도 아래에서 직접 적을 수 있습니다.</div></div>` : ''}
  ${(r.errors || []).length ? `<div class="card small" style="margin-bottom:16px"><b class="down">판매 보고서를 읽지 못했습니다</b><div class="muted">${r.errors.map(esc).join('<br>')}</div></div>` : ''}
  ${curs.length > 1 ? `<div class="segmented" style="margin-bottom:16px">${curs.map((c) => `<button class="${c.currency === state.salesCur ? 'on' : ''}" data-act="sales-cur" data-cur="${esc(c.currency)}">${esc(c.currency)}</button>`).join('')}</div>` : ''}
  <div class="kpis">
    ${kpi(`${days}일 판매`, cur ? money(cur.total, cur.currency) : '—', cur ? (cur.prev_total ? `${miniDelta(cur.total, cur.prev_total) || '<span class="muted">변화 없음</span>'} <span class="muted">이전 ${days}일 대비</span>` : `<span class="muted">이전 ${days}일 기록 없음</span>`) : '')}
    ${kpi('주문', cur ? int(cur.orders) : '—', '<span class="muted">환불은 금액에서 뺍니다</span>')}
    ${kpi('주문당', cur && cur.orders ? money(cur.total / cur.orders, cur.currency) : '—', '')}
    ${kpi('판매 난 제품', `${products.filter((p) => p.total > 0).length}`, `<span class="muted">${curs.length ? curs.map((c) => esc(c.currency)).join(' · ') : '기록 없음'}</span>`)}
  </div>
  <div class="card section"><div class="card-head"><h3>하루 판매</h3></div>
    ${cur ? barChart(dates.map((d, i) => ({ date: d, value: cur.daily?.[i] || 0 })), { height: 200, fmt: tick }) : '<div class="empty">이 기간에 판매 기록이 없습니다.</div>'}</div>
  <div class="card section"><div class="card-head"><h3>제품별</h3></div>
    ${products.length ? `<table><thead><tr><th>제품</th><th class="num">판매</th><th class="num">주문</th><th class="num">추이</th></tr></thead><tbody>
    ${products.map((p) => `<tr><td>${p.known ? `<a href="#/p/${enc(p.product)}">${esc(p.label)}</a>` : esc(p.label)}</td><td class="num">${money(p.total, p.currency)}</td><td class="num">${int(p.orders)}</td><td class="num">${sparkline(p.daily, 96, 24)}</td></tr>`).join('')}
    </tbody></table>` : '<div class="empty">이 기간에 판매 기록이 없습니다.</div>'}</div>
  <div class="grid-2 section">
    <form class="card" data-act="sale-add">
      <div class="card-head"><h3>판매 적기</h3></div>
      <p class="small muted" style="margin:0 0 12px">홈페이지·다른 스토어처럼 Play 밖에서 판 것.</p>
      <div class="form-grid">
        <div class="field"><label>날짜</label><input name="date" type="date" value="${today}" required></div>
        <div class="field"><label>제품</label><select name="product" required>${ps.map((p) => `<option value="${esc(p.id)}">${esc(p.name)}</option>`).join('')}</select></div>
        <div class="field"><label>금액</label><input name="amount" type="number" step="any" placeholder="13000" required></div>
        <div class="field"><label>통화</label><input name="currency" value="${esc(state.salesCur || 'KRW')}" maxlength="3" placeholder="KRW" required></div>
        <div class="field"><label>어디서</label><input name="source" placeholder="홈페이지 · Gumroad …"></div>
        <div class="field"><label>메모</label><input name="note" placeholder="선택"></div>
      </div>
      <div class="row" style="margin-top:16px"><span class="spacer"></span><button class="btn primary">적기</button></div>
    </form>
    <div class="card"><div class="card-head"><h3>직접 적은 판매</h3><span class="muted small">${(r.entries || []).length}건</span></div>
      ${(r.entries || []).length ? `<div class="list">${r.entries.map((e) => `<div class="list-row"><div class="main"><div class="title">${esc(e.label || e.product)} · ${money(e.amount, e.currency)}</div>
        <div class="meta">${[e.date, e.source, e.note].filter(Boolean).map(esc).join(' · ')}</div></div>
        <button class="btn ghost sm danger" data-act="sale-del" data-id="${esc(e.id)}">지우기</button></div>`).join('')}</div>` : '<div class="empty">아직 없습니다.</div>'}</div>
  </div>`
}

// ---- 메모함 -----------------------------------------------------------------

async function inboxPage() {
  /* 메모함은 내가 남긴 메모 전용 (변경, 2026-11-27) — 에이전트(자가 관리)가 만든 product-idea 는 작업 보드의
   * '새 제품 아이디어' 카드에서 본다. 여기선 개인 메모만 관리한다. */
  const list = byType('workbench').filter((w) => w.kind !== 'product-idea' && ownerMemo(w) && !['promoted', 'archived', 'discarded'].includes(String(w.status).toLowerCase()))
    .sort((a, b) => String(b.updated_at || '').localeCompare(String(a.updated_at || '')))
  return `
  <div class="page-head"><div class="titles"><h1>메모함</h1><div class="subtitle">먼저 담고 나중에 제품·할 일로 옮깁니다. 에이전트가 남긴 메모는 기본으로 숨깁니다.</div></div>
    <button class="btn ghost sm" data-act="memo-toggle-agent">${state.memoShowAgent ? '에이전트 기록 숨기기' : '에이전트 기록 보기'}</button></div>
  <form class="card stack-lg" data-act="capture">
    <input name="title" placeholder="떠오른 것 한 줄" autocomplete="off">
    <textarea name="body" rows="3" placeholder="자세히 (선택)"></textarea>
    <div class="row"><span class="spacer"></span><button class="btn primary">담기</button></div>
  </form>
  <div class="section"><div class="section-head"><h2>담긴 메모</h2><span class="muted small">${list.length}개</span></div>
    <div class="card">${list.length ? `<div class="list">${list.map((w) => `<div class="list-row" data-ctx="memo" data-id="${esc(w.id)}"><div class="main"><div class="title">${esc(w.name)}</div>
      <div class="meta"${stamp(w.updated_at) ? ` title="마지막 수정 ${esc(stamp(w.updated_at))}"` : ''}>${esc(term(w.status))}${w.updated_at ? ` · ${esc(modifiedLabel(w.updated_at) || '')}` : ''}</div></div>
      ${w.kind === 'product-idea' ? `<span class="chip" style="--c:var(--purple)">제품 아이디어</span><button class="btn sm" data-act="idea-plan" data-id="${esc(w.id)}">기획 시작</button>` : ''}
      <button class="btn ghost sm" data-act="memo-edit" data-id="${esc(w.id)}">열기</button>
      <button class="btn ghost sm" data-act="inbox-promote" data-id="${esc(w.id)}">할 일로</button>
      <button class="btn ghost sm" data-act="inbox-archive" data-id="${esc(w.id)}">보관</button></div>`).join('')}</div>` : '<div class="empty">비어 있습니다.</div>'}</div>
  </div>`
}

// ---- 설정 -------------------------------------------------------------------

async function settingsPage() {
  const [ps, pv, ig, sm] = await Promise.all([
    get('/v1/portfolio/settings').catch((e) => ({ error: e.message })),
    get('/v1/providers').catch((e) => ({ error: e.message, providers: [], presets: [] })),
    get('/v1/integrations').catch((e) => ({ error: e.message })),
    get('/v1/portfolio/models').catch((e) => ({ error: e.message })),
  ])
  state.sectionModels = sm
  state.providers = pv
  const s = ps.settings || {}
  const present = ps.present || {}
  const providers = pv.providers || []
  const curP = s.advice_provider || ''
  const curM = s.advice_model || ''
  const def = pv.default || {}
  const pathField = (k, label, hint) => `<div class="field"><label>${label}</label><div class="row"><input name="${k}" value="${esc(s[k] || '')}" placeholder="${hint}" style="flex:1">
    ${s[k] ? `<span class="chip" style="--c:${present[k] ? 'var(--green)' : 'var(--red)'}">${present[k] ? '있음' : '파일 없음'}</span>` : ''}</div></div>`
  const keyChip = (k) => k === 'set' ? chip('DONE', '키 있음') : k === 'missing' ? chip('FAILED', '키 없음') : chip('', '키 필요 없음')
  return `
  <div class="page-head"><div class="titles"><h1>설정</h1><div class="subtitle">이 컴퓨터의 데몬 설정</div></div></div>
  ${ps.error ? `<div class="card empty">연결 설정을 불러오지 못했습니다 · ${esc(ps.error)}</div>` : `
  <form class="card" data-act="save-conn">
    <div class="card-head"><h3>스토어 · 광고 연결</h3></div>
    <div class="stack-lg">
      ${pathField('play_key', 'Google Play 서비스 계정 키 파일', '~/…/play-account.json')}
      ${pathField('admob_client', 'AdMob OAuth 클라이언트 파일', '~/…/admob-client.json')}
      ${pathField('admob_token', 'AdMob 동의 토큰 파일 (비우면 기본 위치)', '~/…/admob-token.json')}
      <div class="field"><label>Play 판매 보고서 버킷</label><div class="row"><input name="play_sales_bucket" value="${esc(s.play_sales_bucket || '')}" placeholder="gs://pubsite_prod_rev_…" style="flex:1">
        ${s.play_sales_bucket ? chip('DONE', '설정됨') : ''}</div>
        <span class="small faint">Play Console › 보고서 다운로드 › 재무 › ‘Cloud Storage URI 복사’ 값을 그대로 붙여 넣으세요. 서비스 계정에 재무 데이터 보기 권한이 필요합니다.</span></div>
    </div>
    <p class="small faint" style="margin:12px 0 0">파일 내용은 화면에 보이지 않고 이 컴퓨터 밖으로 나가지 않습니다.</p>
    <div class="row" style="margin-top:16px">
      <button type="button" class="btn" data-act="admob-auth" ${present.admob_client ? '' : 'disabled title="OAuth 클라이언트 파일이 먼저 필요합니다"'}>${present.admob_token ? 'AdMob 다시 연결' : 'Google 계정으로 AdMob 연결'}</button>
      <span class="spacer"></span><button class="btn primary">저장</button>
    </div>
  </form>`}
  ${integrationsCard(ig)}
  <form class="card section" data-act="save-advice">
    <div class="card-head"><h3>AI 분석 모델</h3></div>
    <p class="small muted" style="margin:0 0 12px">수익 수치·크래시·리뷰 문장이 이 모델의 제공자에게 전송됩니다. 키·경로·코드는 보내지 않습니다.</p>
    <div class="row wrap" style="gap:8px">
      <select name="advice_model" style="min-width:280px">${modelOptions({ groups: modelGroups(pv), value: curP && curM ? `${curP}/${curM}` : '', defaultLabel: `기본 모델 (${def.provider ? `${def.provider} · ${def.model}` : '설정 없음'})` })}</select>
      <span class="spacer"></span><button class="btn primary">저장</button>
    </div>
  </form>
  ${pv.error ? '' : fallbackCard(pv.fallback || { chain: [], custom: false })}
  ${sectionModelsCard(sm, providers)}
  <div class="card section">
    <div class="card-head"><h3>모델 연결</h3><span class="muted small">${providers.length}개</span></div>
    ${pv.error ? `<div class="empty">${esc(pv.error)}</div>` : `<div class="list">${providers.map((p) => `
      <div class="list-row"><div class="main"><div class="row"><span class="title">${esc(p.id)}</span>${p.id === def.provider ? chip('ACTIVE', '기본') : ''}</div>
        <div class="meta ellipsis">${esc(p.api || '')} · 모델 ${p.models?.length || 0}개${p.id === def.provider && def.model ? ` · 기본 ${esc(def.model)}` : ''}</div></div>
        ${keyChip(p.key)}
        <button class="btn ghost sm" data-act="prov-default" data-id="${esc(p.id)}">기본으로</button>
        <button class="btn ghost sm" data-act="prov-models" data-id="${esc(p.id)}">모델 새로고침</button>
        ${p.editable ? `<button class="btn ghost sm danger" data-act="prov-del" data-id="${esc(p.id)}">삭제</button>` : ''}
      </div>`).join('') || '<div class="empty">연결된 모델이 없습니다.</div>'}</div>
    <form class="stack-lg" data-act="prov-add" style="margin-top:16px;padding-top:16px;border-top:1px solid var(--border)">
      <h3>새로 연결</h3>
      <div class="form-grid">
        <div class="field"><label>종류</label><select name="preset" data-act="preset-pick">${(pv.presets || []).map((p) => `<option value="${esc(p.id)}">${esc(p.label || p.id)}</option>`).join('')}</select></div>
        <div class="field"><label>이름</label><input name="id" placeholder="비우면 종류 이름" autocomplete="off"></div>
        <div class="field" data-role="url"><label>주소</label><input name="base_url" placeholder="https://…/v1"></div>
        <div class="field" data-role="key"><label>API 키</label><input name="key" type="password" autocomplete="off" placeholder="키"></div>
      </div>
      <div class="row"><span class="small faint" data-role="key-hint"></span><span class="spacer"></span><button class="btn primary">연결</button></div>
    </form>`}
  </div>
  ${await webAccessCard()}
  ${await webBrandCard()}
  <div class="card section"><div class="card-head"><h3>화면</h3></div>
    <div class="row"><span class="muted">테마</span><span class="spacer"></span>${themeSwitchHtml()}</div></div>
  ${await updateCard()}`
}

/* 베타 업데이트 받기 (새)
 * 변경 전 정책: 업데이트 채널은 `xita update --beta/--stable` 로 그때만 골랐고, 안정판을 깔면 베타를 받지 않았다.
 * 변경 후 정책: 이 스위치가 데몬 `/v1/update` 로 settings.toml `update_channel` 을 저장하고, `xita update` 와 새 버전 알림이 그 채널을 쓴다.
 * 변경 이유: 소유자 요청 (2026-11-03) — 베타 채널을 켜 둬야 베타도 업데이트되게.
 * 영향 범위: 설정 화면. 옛 데몬은 경로가 없어 카드를 숨긴다. */
async function updateCard() {
  const u = await get('/v1/update').catch(() => null)
  if (!u?.ok) return ''
  return `<div class="card section"><div class="card-head"><h3>업데이트</h3><span class="muted small">${esc(u.installed || '로컬 빌드')}</span></div>
    <div class="list"><div class="list-row"><div class="main"><div class="title">베타 업데이트 받기</div>
      <div class="meta">켜면 \`xita update\` 가 변경마다 나오는 베타(예: 0.2.0-beta.N)까지 받습니다. 끄면 정식판만 받습니다.${u.saved ? '' : ' 지금은 깔린 버전을 따르는 중입니다.'}</div></div>
      <input type="checkbox" class="switch" data-act="update-beta" aria-label="베타 업데이트 받기" ${u.channel === 'beta' ? 'checked' : ''}></div></div></div>`
}

// 모델 대체 순서 (settings.toml `fallback`, `/fallback` 과 같은 값)
/* 섹션별 모델 (새)
 * 변경 전 정책: 자가 관리와 기획 위저드의 AI 일은 모두 'AI 분석 모델' 하나를 썼다.
 * 변경 후 정책: 일마다(할 일 정리·리뷰·코드 리뷰·경쟁 조사·새 제품·기획 위저드) 모델을 고르고, 웹 조사를 Aside 에 맡길지·그 모델·생각 깊이를 정한다.
 *   고르지 않은 일은 분석 모델을 따른다 (데몬 /v1/portfolio/models, settings.toml [portfolio.models]·[portfolio.aside]).
 *   (2026-11-03 추가) 섹션마다 추천 모델과 이유를 보이고 목록 맨 위에서 고를 수 있다. Aside 모델은 데몬이 주는 목록에서 고르고,
 *   '웹 조사는 Aside 로' 는 행 오른쪽 끝 스위치다. 맨 위 '자동 조사' 스위치로 섹션 전부를, 섹션마다 행 끝 스위치로 그 섹션을 끈다
 *   (바로 저장, settings.toml `auto_research`·`sections_off`). 기획 위저드는 스위치가 없다. 이슈 정리 섹션이 더해졌다.
 * 변경 이유: 코드 리뷰·검색·제안은 맞는 모델이 다르다 (소유자 요청 2026-11-03). 추천·Aside 모델 선택·스위치 위치도 소유자 요청.
 * 영향 범위: 설정 화면. 옛 데몬은 경로가 없어 카드를 숨기고, 추천·Aside 목록이 없는 데몬이면 그 줄만 빠진다. */
function sectionModelsCard(sm, providers) {
  if (!sm || sm.error || !sm.sections) return ''
  // 공용 선택기 (2026-12-24) — 섹션 모델은 xita connect 목록, Aside 는 데몬이 주는 Aside 목록(평면) + 직접 입력
  const groups = modelGroups({ providers })
  const opts = (cur, rec, follow) => modelOptions({ groups, value: cur, defaultLabel: follow || '분석 모델 따름', recommended: rec })
  const recLine = (rec, cur, why) => rec
    ? `<div class="rec${rec === cur ? ' on' : ''}">${rec === cur ? '추천 모델 사용 중' : `추천: ${esc(rec)}`}${why ? ` — ${esc(why)}` : ''}</div>`
    : why ? `<div class="meta">추천: ${esc(why)} (연결된 모델 중 맞는 것이 없음)</div>` : ''
  const a = sm.aside || {}
  const auto = sm.auto_research !== false
  const am = a.model || ''
  const asideModels = a.models || []
  const asideOpts = modelOptions({ groups: [{ id: '', models: asideModels, missing: false }], value: am, defaultLabel: 'Aside 기본 모델', recommended: a.recommended, custom: true })
  // 직접 입력 (2026-12-09): 고정 목록 밖의 Aside 연결 provider 모델 — 앱 SettingsView asideRows 와 같은 안내·예시
  const asideHint = a.model_hint || 'Aside 에 연결한 provider 이름/모델 id 로 적습니다. 예: openai/gpt-5.6-sol · aside/claude-sonnet-5 (공백 없이)'
  return `<form class="card section sec-models" data-act="save-sections">
    <div class="card-head"><h3>섹션별 모델</h3></div>
    <div class="list"><div class="list-row"><div class="main"><div class="title">자동 조사</div>
      <div class="meta">${auto ? `자가 관리가 아래 섹션들을 주기적으로 돌립니다. 고르지 않은 일은 분석 모델(${esc(sm.base || '기본 선택')})을 따르고, 실패하면 모델 대체 순서로 넘어갑니다.` : '꺼져 있습니다 — 섹션은 모두 쉬고, 스토어 기준 출시·버전 맞추기만 계속합니다.'}</div></div>
      <input type="checkbox" class="switch" data-act="auto-research" aria-label="자동 조사" ${auto ? 'checked' : ''}></div>
    ${sm.sections.map((x) => {
      // follow 가 있는 섹션(검수)은 자동 조사와 상관없이 돈다 (2026-12-28)
      const free = auto || !!x.follow
      const on = x.enabled !== false && (free || !x.toggle)
      return `<div class="list-row sec-row"><div class="main"${on ? '' : ' style="opacity:.5"'}><div class="title">${esc(x.label)}</div><div class="meta">${esc(x.hint || '')}</div>${recLine(x.recommended, x.value || '', x.why)}</div>
      <div class="sec-ctrl${sm.efforts ? ' sec-ctrl-aside' : ''}"><select name="sec:${esc(x.id)}" data-cur="${esc(x.value || '')}">${opts(x.value || '', x.recommended, x.follow)}</select>
      ${sm.efforts ? `<select name="eff:${esc(x.id)}" data-cur="${esc(x.effort || '')}" aria-label="${esc(x.label)} 생각 깊이">${effortOptions({ efforts: sm.efforts, value: x.effort || '', defaultLabel: `생각 깊이: 기본${x.default_effort ? ` (${x.default_effort})` : ''}` })}</select>` : ''}
      ${x.toggle ? `<input type="checkbox" class="switch" data-act="sec-on" data-id="${esc(x.id)}" aria-label="${esc(x.label)}" ${x.enabled !== false ? 'checked' : ''} ${free ? '' : 'disabled'}>` : '<span class="switch-gap"></span>'}</div></div>`
    }).join('')}
      <div class="list-row"><div class="main"><div class="title">웹 조사는 Aside 로</div>
        <div class="meta">${a.installed ? '경쟁 제품·새 제품 조사 때 Aside 브라우저 에이전트가 스토어·웹사이트·리뷰를 직접 열어 봅니다 (읽기만, 제품마다 몇 분).' : 'aside CLI 가 없습니다 — 없으면 스토어 검색만 씁니다.'}</div></div>
        <input type="checkbox" class="switch" name="aside_enabled" data-act="aside-on" aria-label="웹 조사는 Aside 로" ${a.installed && a.enabled !== false ? 'checked' : ''} ${a.installed ? '' : 'disabled'}></div>
      ${a.installed ? `<div class="list-row sec-row"><div class="main"><div class="title">Aside 모델</div>${recLine(a.recommended, am, '페이지를 여러 번 오가는 긴 조사라 속도와 품질의 균형')}</div>
        <div class="sec-ctrl sec-ctrl-aside"><select name="aside_model">${asideOpts}</select>
        <select name="aside_effort">${effortOptions({ efforts: a.efforts || [], value: a.effort || '', defaultLabel: '생각 깊이: Aside 기본' })}</select></div></div>
      <div class="list-row sec-row aside-custom" hidden><div class="main"><div class="title">Aside 모델 직접 입력</div><div class="meta">${esc(asideHint)}</div></div>
        <div class="sec-ctrl"><input name="aside_model_custom" placeholder="openai/gpt-5.6-sol" autocomplete="off" spellcheck="false"></div></div>` : ''}
    </div>
    <div class="row" style="margin-top:16px"><span class="spacer"></span><button class="btn primary">저장</button></div>
  </form>`
}

function fallbackCard(fb) {
  const chain = fb.chain || []
  return `<div class="card section">
    <div class="card-head"><h3>모델 대체 순서</h3><span class="muted small">${chain.length ? `${chain.length}개` : '꺼짐'}${fb.custom ? '' : ' · 설정 파일 값'}</span></div>
    <p class="small muted" style="margin:0 0 12px">재시도까지 실패한 턴을 위에서부터 차례로 이어서 돌립니다. 넘어간 모델은 그 턴에만 쓰고 다음 턴은 원래 모델로 돌아갑니다. 키가 없는 연결은 건너뜁니다.</p>
    <div class="list">${chain.map((e, i) => `
      <div class="list-row"><div class="main"><span class="title">${i + 1}. ${esc(e)}</span></div>
        <button class="btn ghost sm" data-act="fb-move" data-i="${i}" data-d="-1" ${i === 0 ? 'disabled' : ''} aria-label="위로">위로</button>
        <button class="btn ghost sm" data-act="fb-move" data-i="${i}" data-d="1" ${i === chain.length - 1 ? 'disabled' : ''} aria-label="아래로">아래로</button>
        <button class="btn ghost sm danger" data-act="fb-del" data-i="${i}">빼기</button>
      </div>`).join('') || '<div class="empty">대체 모델이 없습니다. 실패한 턴은 그대로 끝납니다.</div>'}</div>
    <div class="row" style="margin-top:12px">
      <button class="btn" data-act="fb-add">모델 더하기</button>
      <span class="spacer"></span>
      ${chain.length ? '<button class="btn ghost sm" data-act="fb-clear">끄기</button>' : ''}
      ${fb.custom ? '<button class="btn ghost sm" data-act="fb-default">설정 파일 값으로</button>' : ''}
    </div>
  </div>`
}

async function saveFallback(chain, msg) {
  state.providers = await put('/v1/providers/fallback', { chain })
  toast(msg, 'ok')
  render()
}

const INTEGRATIONS = [
  ['github', 'GitHub', '저장소의 이슈·PR·릴리스·CI 를 제품 개요에 보여 주고, 이슈를 할 일로 가져옵니다. 저장소는 각 제품 폴더의 git origin 으로 자동 연결됩니다.', 'Personal access token (repo 읽기)'],
  ['linear', 'Linear', '제품 이름과 같은 Linear 프로젝트(또는 제품 정보에 적은 프로젝트)의 이슈 수를 보여 주고, 이슈를 할 일로 가져옵니다.', 'Personal API key'],
]

function integrationsCard(ig) {
  const src = { env: '환경변수', file: '저장된 토큰', keychain: '키체인', gh: 'GitHub CLI 로그인' }
  return `<div class="card section"><div class="card-head"><h3>외부 서비스</h3></div>
    ${ig?.error ? `<div class="empty">${esc(ig.error)}</div>` : `<div class="list">${INTEGRATIONS.map(([k, label, about, hint]) => {
      const st = ig?.[k] || {}
      const status = !st.configured ? chip('', '연결 안 됨') : st.error ? chip('FAILED', '확인 실패') : chip('DONE', '연결됨')
      return `<div class="list-row" style="align-items:flex-start;padding:14px 0"><div class="main">
          <div class="row"><span class="title">${label}</span>${status}${st.account ? `<span class="muted small">${esc(st.account)}${st.source ? ` · ${esc(src[st.source] || st.source)}` : ''}</span>` : ''}</div>
          <div class="meta" style="white-space:normal">${esc(about)}</div>
          ${st.error ? `<div class="small down" style="margin-top:4px">${esc(st.error)}</div>` : ''}
          <form class="row" data-act="int-save" data-service="${k}" style="margin-top:10px;gap:8px">
            <input name="token" type="password" autocomplete="off" placeholder="${esc(hint)}${st.configured ? ' (바꾸려면 새로 입력)' : ''}" style="flex:1">
            <button class="btn sm primary">저장</button>
            ${st.configured && (st.source === 'file' || st.source === 'keychain') ? `<button type="button" class="btn ghost sm danger" data-act="int-del" data-service="${k}" data-label="${label}">끊기</button>` : ''}
          </form></div></div>`
    }).join('')}</div>
    <p class="small faint" style="margin:8px 0 0">토큰은 확인한 뒤 이 컴퓨터(auth.toml)에만 저장되고 화면에 다시 보이지 않습니다.</p>`}
  </div>`
}

function syncPresetForm(form) {
  const pv = state.providers || {}
  const pr = (pv.presets || []).find((p) => p.id === form.elements.preset.value)
  if (!pr) return
  form.elements.base_url.value = pr.base_url || ''
  form.querySelector('[data-role="key"]').style.display = pr.key === 'none' ? 'none' : ''
  form.querySelector('[data-role="key-hint"]').textContent = pr.key === 'none' ? '' : pr.hint || (pr.key === 'optional' ? '키는 없어도 됩니다' : '키가 필요합니다')
}

// ---- 팝 메뉴 ----------------------------------------------------------------

/* 메뉴·상자 토글 (새)
 * 변경 전 정책: 메뉴·상자를 연 단추를 다시 누르면 닫혔다가 바로 다시 열렸다 (바깥을 눌러야만 닫혔다).
 * 변경 후 정책: 연 단추를 다시 누르면 닫힌다. 채팅 단추(data-ws)는 상태 줄을 다시 그려 단추가 바뀌어도 같은 이름이면 같은 단추로 본다.
 * 변경 이유: 모델·effort·메트릭·브랜치·경로를 한 번 더 눌러 닫게 (소유자 2026-11-04).
 * 영향 범위: xita 웹의 팝 메뉴·읽기 전용 상자 전부 (닫는 다른 규칙 — 바깥 누름·Esc — 은 그대로). */
let menuAnchor = null
function menuOpenFor(el) {
  const m = document.getElementById('popmenu')
  return !!m && !!el && (menuAnchor === el || (!!el.dataset.ws && m.dataset.for === el.dataset.ws))
}
function placeMenu(m, anchor) {
  menuAnchor = anchor
  m.dataset.for = anchor.dataset.ws || ''
  document.body.appendChild(m)
  const r = anchor.getBoundingClientRect()
  const mw = m.offsetWidth, mh = m.offsetHeight
  m.style.left = Math.max(8, Math.min(r.left, innerWidth - mw - 8)) + 'px'
  m.style.top = (r.bottom + mh + 8 > innerHeight ? Math.max(8, r.top - mh - 4) : r.bottom + 4) + 'px'
}

/** entries: { label, run, cls? } · { sep } · { hint } */
function showMenu(anchor, entries) {
  closeMenu()
  const m = document.createElement('div')
  m.className = 'menu'
  m.id = 'popmenu'
  entries.forEach((e) => {
    if (e.sep) return m.appendChild(Object.assign(document.createElement('div'), { className: 'sep' }))
    if (e.hint) return m.appendChild(Object.assign(document.createElement('div'), { className: 'hint', textContent: e.hint }))
    const b = document.createElement('button')
    b.textContent = e.label
    if (e.cls) b.className = e.cls
    b.onclick = () => { closeMenu(); guard(e.run) }
    m.appendChild(b)
  })
  placeMenu(m, anchor)
}
function closeMenu() { document.getElementById('popmenu')?.remove(); menuAnchor = null }

/* 컨텍스트 링 (새)
 * 변경 전 정책: 상태 줄에 모델·API 글자와 게이지 아이콘 + "ctx N%" 글자를 보였다.
 * 변경 후 정책: 컨텍스트를 얼마나 채웠는지 원형 진행 링 하나로 보인다. 60% 미만 초록, 80% 미만 노랑, 그 위 빨강. 모르면 빈 링.
 * 변경 이유: 입력창 아래는 아이콘만으로 충분하다 (소유자 2026-11-04).
 * 영향 범위: xita 웹 채팅 상태 줄. 메트릭 상자는 그대로 (링을 누르면 뜬다). */
function ctxRing(pct) {
  const r = 6.5, c = 2 * Math.PI * r
  const p = Math.max(0, Math.min(100, pct ?? 0))
  const color = pct == null ? 'var(--text-3)' : p >= 80 ? 'var(--red)' : p >= 60 ? 'var(--yellow)' : 'var(--green)'
  return `<svg class="ctx-ring" viewBox="0 0 16 16" aria-hidden="true"><circle class="track" cx="8" cy="8" r="${r}" fill="none" stroke-width="2"/>
    <circle class="fill" cx="8" cy="8" r="${r}" fill="none" stroke="${color}" stroke-width="2" stroke-linecap="round" stroke-dasharray="${c.toFixed(2)}" stroke-dashoffset="${(c * (1 - p / 100)).toFixed(2)}"/></svg>`
}

/** 버튼 옆에 띄우는 읽기 전용 상자 (메뉴와 같은 자리·닫기 규칙) */
function showPopover(anchor, html) {
  closeMenu()
  const m = Object.assign(document.createElement('div'), { className: 'menu popover', id: 'popmenu', innerHTML: html })
  placeMenu(m, anchor)
  return m
}

/* 턴 메트릭 (새) — xita cli 메트릭 줄(`metrics.rs`)과 같은 정의
 * 변경 전 정책: xita 웹 채팅은 컨텍스트 % 만 글자로 보였다. 시간·TTFT·TPS·캐시 같은 턴 메트릭은 xita cli 에만 있었다.
 * 변경 후 정책: 턴 이벤트로 xita cli 와 같은 값을 잰다. TTFT = 시작→첫 답 글자, TPS = 출력 토큰 ÷ 생성 시간(도구 시간 빼고,
 *   250ms 미만이면 내지 않음), cache = 입력 중 캐시 적중 비율(내림), write = 새로 캐시에 쓴 토큰, stall = 같은 step 안 1초 이상 빈 구간.
 *   토큰·비용은 턴 요약 값. 상태 줄의 게이지 아이콘(컨텍스트 %)을 누르면 모두 보인다.
 * 변경 이유: 앱·웹에서도 cli 와 같은 메트릭을 보게 (소유자 2026-11-04).
 * 영향 범위: xita 웹 채팅 표시만. */
/* 턴 시작 시각 (변경, 2026-11-16)
 * 변경 전 정책: newTurn() 의 started 는 항상 지금(이 페이지의 performance.now())이었다. 다시 붙은 턴(새로고침·다른 기기)은
 *   watch/turn 을 받은 지금부터 "작업 중" 시간을 세, 새로고침할 때마다 0부터 다시 셌다 — 턴을 시작한 화면(데스크톱)과 어긋났다.
 * 변경 후 정책: watch/turn 이 서버 시작 시각 t(epoch ms)를 주면 페이지 시계를 그 시각으로 되돌려 started 에 넣는다.
 *   제 턴은 종전대로 지금. 진행 줄·과정 상자 머리가 모두 이 시계를 쓴다. 옛 데몬(t 없음)은 종전대로 지금부터.
 * 변경 이유: 작업 중 새로고침하면 웹과 데스크톱의 작업 중 시간이 다르게 표시됐다 (소유자 2026-11-16).
 * 영향 범위: 턴 경과 표시의 기준 시각만. 메트릭(TTFT·TPS)은 제 턴 기준이라 그대로. */
function newTurn(t) {
  const started = t ? performance.now() - (Date.now() - t) : performance.now()
  return { started, epoch: t || Date.now(), ended: null, firstText: null, roundFirst: null, lastDelta: null, broken: true, gen: 0, stalls: [], tools: 0, steps: 0, usage: { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0, cost_usd: null }, reason: '' }
}

/* 미니맵 높이 맞춤 (새, 2026-11-19) — xita 데스크탑 ChatMinimap.layout 과 같은 규칙
 * 변경 전 정책: 표시 개수 상한이 40 고정이라, 짧은 창에서는 미니맵 max-height(78%)에 잘려 아래쪽 표시를 누를 수 없었다.
 * 변경 후 정책: 가용 높이에서 (1) 최소 자리 7px 로 들어가는 개수만 고르고 (2) 그래도 넘치면 전체 크기를 비율로 줄인다.
 * 변경 이유: 미니맵이 길어지면 채팅 응답 영역에서 잘린다 (사용자 처리메모 13, 2026-11-19). 앱과 웹을 같이 맞춘다.
 * 영향 범위: 미니맵 표시 수·크기만. 누르면 그 메시지로 가는 동작과 색 규칙은 그대로. */
function mapFit(count, avail) {
  const pad = 12, slot = 14, minSlot = 7
  // 높이를 아직 모르면(레이아웃 전·숨김) 예전 규칙 그대로 — 표시를 하나로 줄이지 않는다
  if (!Number.isFinite(avail) || avail <= 0 || count <= 0) return { limit: Math.min(count, 40), scale: 1 }
  const room = Math.max(minSlot, avail - pad)
  const limit = Math.max(1, Math.min(40, count, Math.floor(room / minSlot)))
  const need = limit * slot - 3
  return { limit, scale: need > room ? Math.max(0.3, room / need) : 1 }
}

/* 채팅 공통 규칙 (새, 2026-11-14) — xita cli(tui.rs tool_group_header·secret_key, metrics.rs dur·file_change)·
 *   xita 데스크탑(ChatRules.swift)과 글자 그대로 같은 문구·기준. 한쪽을 고치면 셋을 같이 고친다.
 * 변경 전 정책: 도구 묶음 머리는 "도구 N개 · M개 실패" 하나였다. 도구 호출 인자는 받은 글 그대로(앞 160자) 보였다.
 * 변경 후 정책: 묶음 머리는 종류(탐색·실행·수정·위임·기타)별 개수 — 결과 없는 호출이 있고 응답 중이면 진행형, 아니면 완료형,
 *   실패가 있으면 " · M개 실패". 호출 인자는 비밀 키(소문자·`-`→`_` 로 맞춘 키가 이름과 같거나 `_이름` 으로 끝남) 값을
 *   "[redacted]", 긴 본문(content·old_string·new_string 80자 초과)을 "[N자]" 로 보인다. 시간은 "N초 · N분 R초 · N시간 M분".
 *   수정 결과 첫 줄 `edited|created|overwrote <경로> (+A -D)` 로 턴의 변경 파일을 센다. 20줄·15,000자 넘는 붙여넣기는
 *   `[Paste #n +N lines]` 토큰으로 접고 보낼 때 `<pasted #n>` 블록으로 붙인다 (xita cli 와 같은 형식).
 * 변경 이유: 세 화면이 같은 말을 쓰게.
 * 영향 범위: xita 웹 채팅 표시·입력. 모델에 보내는 인자·세션 기록은 그대로 (붙여넣기만 펼친 글을 보낸다). */
const TOOL_KINDS = {
  explore: new Set(['read_file', 'grep', 'glob', 'web_search', 'web_fetch', 'context_recall', 'memory_read', 'skill', 'clock', 'job_output', 'xita_work', 'xita_records', 'xita_projects', 'xita_store_listing', 'xita_marketing']),
  run: new Set(['shell', 'job_kill']),
  change: new Set(['edit_file', 'write_file']),
  agent: new Set(['agent']),
}
const TOOL_KIND_TEXT = {
  explore: (n, on) => `${commas(n)}건 탐색${on ? ' 중' : '함'}`,
  run: (n, on) => `명령 ${commas(n)}개 실행${on ? ' 중' : '함'}`,
  change: (n, on) => `파일 ${commas(n)}개 수정${on ? ' 중' : '함'}`,
  agent: (n, on) => `하위 작업 ${commas(n)}개 ${on ? '진행 중' : '마침'}`,
  other: (n, on) => `도구 ${commas(n)}개 ${on ? '쓰는 중' : '씀'}`,
}
function toolKind(name) {
  for (const k of ['explore', 'run', 'change', 'agent']) if (TOOL_KINDS[k].has(name)) return k
  return 'other'
}
/** 줄 글자에서 도구 이름 (`→ name …` · `← name …`) */
const toolLineName = (l) => l.name || (String(l.text).match(/^[→←] (\S+)/) || [])[1] || ''

/** 도구 묶음 머리. `running` 은 응답 중이고 이 묶음이 마지막일 때 */
function toolGroupHeader(lines, running = false) {
  const calls = lines.filter((l) => l.text.startsWith('→ '))
  const results = lines.filter((l) => l.text.startsWith('← '))
  const counts = { explore: 0, run: 0, change: 0, agent: 0, other: 0 }
  const paths = new Set()
  let unknown = 0
  for (const l of calls.length ? calls : results) {
    const k = toolKind(toolLineName(l))
    if (k === 'change' && l.text.startsWith('→ ')) { if (l.path) paths.add(l.path); else unknown++ }
    else counts[k]++
  }
  counts.change += paths.size + unknown
  const on = running && calls.length > results.length
  const parts = ['explore', 'run', 'change', 'agent', 'other'].filter((k) => counts[k] > 0).map((k) => TOOL_KIND_TEXT[k](counts[k], on))
  let out = parts.length ? parts.join(' · ') : '도구 1개 씀'
  const failed = lines.filter((l) => l.err).length
  if (failed > 0) out += ` · ${failed}개 실패`
  return out
}

const SECRET_KEYS = ['token', 'secret', 'password', 'passwd', 'api_key', 'apikey', 'authorization', 'cookie']
function secretKey(k) {
  const key = String(k).toLowerCase().replace(/-/g, '_')
  return SECRET_KEYS.some((s) => key === s || key.endsWith(`_${s}`))
}
/** 호출 줄에 보일 인자 — JSON 이 아니거나 바꿀 것이 없으면 받은 글 그대로 */
function redactArgs(raw) {
  let v
  try { v = JSON.parse(raw) } catch { return raw }
  let changed = false
  const walk = (x) => {
    if (Array.isArray(x)) return x.map(walk)
    if (!x || typeof x !== 'object') return x
    const o = {}
    for (const [k, val] of Object.entries(x)) {
      const n = typeof val === 'string' ? [...val].length : 0
      if (secretKey(k)) { o[k] = '[redacted]'; changed = true }
      else if (['content', 'old_string', 'new_string'].includes(k.toLowerCase()) && n > 80) { o[k] = `[${commas(n)}자]`; changed = true }
      else o[k] = walk(val)
    }
    return o
  }
  const out = walk(v)
  return changed ? JSON.stringify(out) : raw
}
/** 인자 JSON 의 "path" (수정 파일 세기) */
function argPath(raw) {
  try { const p = JSON.parse(raw)?.path; return typeof p === 'string' ? p : null } catch { return null }
}

/** 걸린 시간 글자 (ms): 60초 미만 "N초", 1시간 미만 "N분 R초"(나머지가 있을 때), 그 위 "N시간 M분"(분이 있을 때). 최소 1초 */
function durKo(ms) {
  const s = Math.max(1, Math.round(ms / 1000))
  if (s < 60) return `${s}초`
  if (s < 3600) { const m = Math.floor(s / 60), r = s % 60; return r ? `${m}분 ${r}초` : `${m}분` }
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60)
  return m ? `${h}시간 ${m}분` : `${h}시간`
}
/** 진행 줄 시계 m:ss */
function clockText(ms) {
  const s = Math.max(0, Math.floor(ms / 1000))
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`
}

/** 수정 결과 첫 줄 → { path, add, del } (아니면 null) */
function fileChange(content) {
  const m = String(content || '').split('\n', 1)[0].match(/^(edited|created|overwrote) (.+?) \(\+(\d+) -(\d+)\)/)
  return m ? { path: m[2], add: Number(m[3]), del: Number(m[4]) } : null
}

const PASTE_MIN_LINES = 20
const PASTE_MIN_CHARS = 15000
/** 줄 수 (끝 줄바꿈 하나는 줄로 세지 않는다 — Rust `str::lines` 와 같다) */
const lineCount = (s) => (s ? s.replace(/\n$/, '').split('\n').length : 0)
/** 입력에 토큰이 남은 붙여넣기만 메시지 끝에 `<pasted #n>` 블록으로 붙인다 */
function expandPastes(text, pastes) {
  const blocks = pastes.filter((p) => text.includes(`[Paste #${p.n} `)).map((p) => `<pasted #${p.n}>\n${p.text}\n</pasted>`)
  return blocks.length ? `${text}\n\n${blocks.join('\n\n')}` : text
}

/** 백틱 안 글이 파일 경로인가 (`src/a.ts`, `a.ts:42`, `/Users/…/x.swift`) → { path, line } */
const PATH_EXT = 'js|mjs|cjs|jsx|ts|tsx|vue|svelte|json|jsonc|md|mdx|txt|rs|toml|lock|swift|kt|kts|java|gradle|go|py|rb|sh|zsh|bash|yaml|yml|css|scss|html|xml|plist|sql|c|h|cc|cpp|hpp|m|mm|cs|dart|php|ini|env|conf|log|csv|svg'
const PATH_RE = new RegExp(String.raw`^((?:\.{1,2}\/|\/)?(?:[\w.+-]+\/)*[\w+-][\w.+-]*\.(?:${PATH_EXT})|(?:\.{1,2}\/|\/)?[\w.+-]+(?:\/[\w.+-]+)+\/?)(?::(\d+)(?::\d+)?)?$`, 'i')
function pathOf(code) {
  if (code.includes('://') || code.length > 240 || /^\/v\d+\//.test(code)) return null
  const m = code.match(PATH_RE)
  return m ? { path: m[1], line: m[2] ? Number(m[2]) : null } : null
}

/* 글자 등장 (새, 2026-11-14)
 * 변경 전 정책: 응답 중인 답은 새 글자가 프레임마다 툭툭 붙었다.
 * 변경 후 정책: 마지막 블록에서 새로 온 글자만 300ms 에 걸쳐 나타나게 한다. 글은 처음부터 다 들어가 있고 투명도만 바뀌므로
 *   높이가 흔들리지 않는다. 다시 그려도 이어서 나타나게 등장 시각만큼 animation-delay 를 당긴다. 코드 블록·미리보기는 빼고,
 *   한 번에 600자 넘게 오거나 움직임 줄이기 설정이면 하지 않는다.
 * 변경 이유: 흐르는 답을 읽기 편하게 (2026-11-14).
 * 영향 범위: xita 웹 채팅에서 응답 중인 답 글자의 투명도만. 글·배치는 그대로. */
const REVEAL_MS = 300
const REVEAL_MAX = 600
const revealFilter = { acceptNode: (n) => (n.parentElement?.closest('pre, svg, iframe') ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT) }
function revealText(root) {
  const out = []
  const w = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, revealFilter)
  for (let n = w.nextNode(); n; n = w.nextNode()) out.push(n)
  return out
}
/** ranges: [{ from, to, t }] — 글자 위치(코드 블록 밖 글 기준)와 나타나기 시작한 시각 */
function revealRanges(root, ranges, now) {
  if (!ranges.length) return
  let pos = 0
  for (const n of revealText(root)) {
    const start = pos, end = pos + n.data.length
    pos = end
    const cuts = ranges.filter((r) => r.to > start && r.from < end)
    if (!cuts.length) continue
    const frag = document.createDocumentFragment()
    let at = 0
    for (const r of cuts) {
      const a = Math.max(r.from, start) - start, b = Math.min(r.to, end) - start
      if (a > at) frag.append(n.data.slice(at, a))
      const s = document.createElement('span')
      s.className = 'md-reveal'
      s.style.animationDelay = `${-Math.round(now - r.t)}ms`
      s.textContent = n.data.slice(Math.max(a, at), b)
      frag.append(s)
      at = b
    }
    if (at < n.data.length) frag.append(n.data.slice(at))
    n.replaceWith(frag)
  }
}
const reduceMotion = () => matchMedia?.('(prefers-reduced-motion: reduce)').matches

/* 추론 머리 (변경, 2026-11-14)
 * 변경 전 정책: 추론은 늘 "생각" 이라는 접힌 머리였다.
 * 변경 후 정책: 흐르는 동안 "생각 중 — {마지막 줄 앞 60자}", 끝나면 "{걸린 시간} 생각함"(첫 추론 조각 ~ 추론이 아닌 다음 이벤트),
 *   시간을 모르면(이어가기 기록) "생각". xita 데스크탑과 같은 문구, xita cli 는 `◦ 추론 N자 · {시간}`.
 * 변경 이유: 접어 둔 채로 무엇을 얼마나 생각하는지 보이게 (2026-11-14).
 * 영향 범위: xita 웹 채팅 추론 머리 글자. */
function reasoningHead(it) {
  if (it.t1 != null && it.t0 != null) return `${durKo(it.t1 - it.t0)} 생각함`
  if (!it.live) return '생각'
  const last = String(it.text || '').split('\n').map((l) => l.trim()).filter(Boolean).pop()
  return last ? `생각 중 — ${clip(last, 60)}` : '생각 중'
}

/** 내 말에 붙인 `<pasted #n>` 블록은 접어서 보인다 (복사는 원문 그대로) */
function pastedHtml(text) {
  const re = /<pasted #(\d+)>\n([\s\S]*?)\n<\/pasted>/g
  let out = ''
  let at = 0
  let m
  while ((m = re.exec(text))) {
    out += esc(text.slice(at, m.index))
    out += `<details class="ws-pasted"><summary>붙여넣은 글 #${m[1]} · ${commas(lineCount(m[2]))}줄</summary><pre>${esc(m[2])}</pre></details>`
    at = m.index + m[0].length
  }
  return out + esc(text.slice(at))
}

/* 메시지·턴 시각 포맷 (변경)
 * 변경 전 정책: 오늘 HH:mm · 어제 '어제 HH:mm' · 그 밖 'MM-DD HH:mm' 의 상대 표기였다.
 * 변경 후 정책: 늘 풀포맷 'YYYY-MM-DD HH:mm'. 웹·데스크탑·CLI 같은 규칙.
 * 변경 이유: 터미널 세션은 계속 떠 있고 스크롤 버퍼는 다시 그리지 않아, 날이 바뀌면 상대 표기가 틀려진다 (소유자 지시).
 * 영향 범위: 메시지 시각 스팬과 턴 머리의 시작–끝 시각. 소요 문구(durKo)는 그대로. */
const whenText = (ms) => {
  const d = new Date(ms)
  const p = (n) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

/** 도구별 결과 원문 — shell 은 끝 200줄(끝에서 2만 자), 수정·실패는 앞 2만 자, 그 밖은 앞 40줄 미리보기 (xita 데스크탑과 같다) */
function toolOut(name, content, err) {
  if (!content) return null
  if (err || toolKind(name) === 'change') return content.length > 20000 ? `${content.slice(0, 20000)}\n…` : content
  if (name === 'shell') {
    const ls = content.split('\n')
    let t = ls.slice(-200).join('\n')
    if (t.length > 20000) t = t.slice(-20000)
    return ls.length > 200 ? `… 앞 ${commas(ls.length - 200)}줄 생략\n${t}` : t
  }
  return toolPreview(content)
}

/** @경로 자동완성에서 빼는 폴더 (숨김 이름은 따로 뺀다) */
const COMPLETE_SKIP = new Set(['node_modules', 'target', '.build', '.git'])

/** 브라우저 알림 — 탭을 보고 있지 않을 때만, 권한이 있을 때만 (Workspace.notify 주석) */
function chatNotify(body) {
  if (!('Notification' in window) || !window.isSecureContext || Notification.permission !== 'granted') return
  if (!document.hidden && document.hasFocus()) return
  try { new Notification('xita', { body, tag: 'xita-chat' }) } catch {}
}
/** 알림 권한은 처음 보낼 때 한 번 묻는다 (보내기 누름 안에서) */
function askNotify() {
  if (!('Notification' in window) || !window.isSecureContext || Notification.permission !== 'default') return
  try { Notification.requestPermission()?.catch?.(() => {}) } catch {}
}

/* 도구 결과 미리보기: 앞 40줄(줄마다 400자) + 남은 줄 수. CLI 는 2000줄까지 두지만 채팅 스크롤에선 40줄이면 충분하다 */
function toolPreview(content) {
  if (!content) return null
  const lines = content.split('\n')
  let out = lines.slice(0, 40).map((l) => (l.length > 400 ? `${l.slice(0, 400)}…` : l)).join('\n')
  if (lines.length > 40) out += `\n… +${lines.length - 40}줄`
  return out || null
}
function turnRound(t, now) {
  if (t.roundFirst != null) { t.gen += now - t.roundFirst; t.roundFirst = null }
  t.broken = true
}
function turnEvent(t, name, v) {
  if (!t || t.ended != null) return
  const now = performance.now()
  if (name === 'text' || name === 'reasoning') {
    if (name === 'text' && t.firstText == null) t.firstText = now
    if (t.roundFirst == null) t.roundFirst = now
    if (t.lastDelta != null && !t.broken && now - t.lastDelta >= 1000) t.stalls.push(now - t.lastDelta)
    t.lastDelta = now
    t.broken = false
  } else if (name === 'tool/call') { t.tools++; t.broken = true }
  else if (name === 'step/start') t.broken = true
  else if (name === 'step/end') {
    turnRound(t, now)
    t.steps++
    const u = v.usage || {}
    for (const k of ['input_tokens', 'output_tokens', 'cache_read_tokens', 'cache_write_tokens']) t.usage[k] += u[k] || 0
    if (u.cost_usd != null) t.usage.cost_usd = (t.usage.cost_usd || 0) + u.cost_usd
  } else if (name === 'summary' || name === 'error') {
    turnRound(t, now)
    t.ended = now
    if (v.usage && (v.usage.input_tokens || v.usage.output_tokens)) t.usage = { ...t.usage, ...v.usage }
    if (v.steps) t.steps = v.steps
    t.reason = v.reason || (name === 'error' ? 'Failed' : '')
  }
}
function msText(ms) {
  if (ms < 1000) return `${Math.round(ms)}ms`
  const s = ms / 1000
  if (s < 10) return `${s.toFixed(1).replace(/\.0$/, '')}s`
  if (s < 60) return `${Math.round(s)}s`
  const m = Math.floor(s / 60)
  if (m < 60) return `${m}m ${Math.round(s % 60)}s`
  return `${Math.floor(m / 60)}h ${m % 60}m`
}
function commas(n) { return Number(n || 0).toLocaleString('en-US') }
function turnRows(t) {
  if (!t) return []
  const now = t.ended ?? performance.now()
  const u = t.usage
  const rows = [['상태', t.ended == null ? '응답 중' : t.reason || '끝남']]
  if (u.output_tokens > 0 && t.gen >= 250) rows.push(['TPS', (u.output_tokens / (t.gen / 1000)).toFixed(1)])
  if (t.firstText != null) rows.push(['TTFT', msText(t.firstText - t.started)])
  rows.push(['소요 시간', msText(now - t.started)])
  if (u.input_tokens) rows.push(['입력', commas(u.input_tokens)])
  if (u.output_tokens) rows.push(['출력', commas(u.output_tokens)])
  if (u.input_tokens && u.cache_read_tokens > 0 && u.cache_read_tokens <= u.input_tokens) rows.push(['캐시 적중', `${Math.floor((u.cache_read_tokens * 100) / u.input_tokens)}% · ${commas(u.cache_read_tokens)}`])
  if (u.cache_write_tokens) rows.push(['캐시 쓰기', commas(u.cache_write_tokens)])
  if (t.tools) rows.push(['도구', commas(t.tools)])
  if (t.steps) rows.push(['step', commas(t.steps)])
  if (u.cost_usd != null) rows.push(['비용', u.cost_usd < 0.01 ? `$${u.cost_usd.toFixed(4)}` : `$${u.cost_usd.toFixed(2)}`])
  if (t.stalls.length) rows.push(['멈칫', `${msText(Math.max(...t.stalls))} × ${t.stalls.length}`])
  return rows
}

// ---- 제품 채팅 ---------------------------------------------------------------

/* 제품 채팅 (새)
 * 변경 전 정책: xita 웹 제품 화면은 현황 탭만 있었다. 에이전트 대화는 xita cli·xita 데스크탑에서만 했다.
 * 변경 후 정책: 제품 머리에 '현황 | 채팅' 전환을 두고, 채팅은 제품 폴더(구성이 여럿이면 공통 상위 폴더, 아니면 저장소)에서
 *   데몬 세션을 연다 (그 폴더의 최근 대화를 잇는다). 오른쪽 사이드바에 터미널(데몬 PTY)·탐색기·Git·브라우저.
 *   제품마다 화면을 들고 있어 다른 메뉴에 다녀와도 대화·터미널이 이어진다. xita 데스크탑 제품 채팅과 같은 동작이다.
 * 변경 이유: xita 데스크탑과 같은 기능을 xita 웹에도 (사용자 요청).
 * 영향 범위: 화면만. 데몬 세션 API 와 `/v1/dev/*` 를 부른다. */

const workspaces = new Map()
/** 제품마다 마지막으로 본 화면 (overview | chat) — 메뉴에서 제품을 누르면 그 화면으로 */
const wsMode = new Map()
const EFFORTS = ['none', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra', 'default']
const EFFORT_COLOR = { none: 'var(--blue)', low: 'var(--green)', medium: '#c9a400', high: 'var(--orange)', xhigh: 'var(--red)', max: 'var(--red)', ultra: 'var(--purple)' }

/* 공용 모델·추론 선택기 (새, 2026-12-24 · 전 화면 적용 같은 날)
 * 변경 전 정책: 모델·추론 고르기를 화면마다(작업 시작·기획 두 곳·설정의 분석·섹션별·Aside·대체 순서·기본 모델·채팅) 템플릿 안에서
 *   따로 만들었다. 옵션 모양(평면 'provider · model' 과 provider 묶음이 섞임)·'기본' 표시·키 없음 표시가 화면마다 달랐다.
 * 변경 후 정책: 모든 화면이 아래 조각만 쓴다. 값은 'provider/model'(빈 값 = 기본), id 가 빈 묶음은 값이 모델 이름 그대로인 평면 목록(Aside).
 *   - modelGroups(providers 응답) / groupModels(평면 목록) → 묶음 [{ id, models, missing }]
 *   - modelOptions: 추천 줄 · 기본 줄 · 목록 밖 지금 값(keepUnknown) · provider 별 optgroup(키 없음 표시) · 직접 입력(custom)
 *   - effortOptions: 기본 줄 + 추론 목록 (MODEL_EFFORTS, 데몬이 목록을 주는 화면은 그 목록)
 *   - modelMenuEntries / effortMenuEntries: 팝업 메뉴(showMenu) 항목 — provider 이름 줄 아래 모델, 지금 값에 체크
 *   - modelEffortFields: '모델 ▾ 추론 ▾' 한 줄 (마케팅)
 * 변경 이유: 같은 선택기를 화면마다 복사하지 않고 한 곳에서 고치게 (소유자 요청 2026-12-24). 앱 XitaAgent ModelPicker 와 짝.
 * 영향 범위: 모델·추론을 고르는 xita 웹 모든 화면의 옵션 모양. 각 화면이 저장하는 값·API 는 그대로다. */
/** 고를 수 있는 추론 (기본 줄은 따로 붙인다) — 앱 ModelChoices.efforts 와 같다 */
const MODEL_EFFORTS = EFFORTS.filter((e) => e !== 'default')

/** `GET /v1/providers` 응답 → 묶음 (모델이 있는 provider 만) */
function modelGroups(pv) {
  return (pv?.providers || []).filter((p) => (p.models || []).length).map((p) => ({ id: p.id, models: p.models, missing: p.key === 'missing' }))
}

/** 평면 'provider/model' 목록(채팅 세션) → 묶음. 처음 나온 순서를 지킨다 */
function groupModels(flat) {
  const out = []
  for (const v of flat || []) {
    const i = v.indexOf('/')
    const id = i > 0 ? v.slice(0, i) : ''
    const m = i > 0 ? v.slice(i + 1) : v
    const g = out.find((x) => x.id === id)
    if (g) g.models.push(m)
    else out.push({ id, models: [m], missing: false })
  }
  return out
}

const groupValue = (g, m) => (g.id ? `${g.id}/${m}` : m)

/** `<select>` 안의 `<option>` 들. defaultLabel 이 null 이면 기본 줄이 없다 */
function modelOptions({ groups, value = '', defaultLabel = '기본 모델', recommended = '', custom = false, keepUnknown = true }) {
  const known = groups.some((g) => g.models.some((m) => groupValue(g, m) === value))
  const cur = value && !known && !keepUnknown ? '' : value
  const opt = (v, label) => `<option value="${esc(v)}"${v === cur ? ' selected' : ''}>${esc(label)}</option>`
  let h = recommended ? `<option value="${esc(recommended)}">추천: ${esc(recommended)}</option>` : ''
  if (defaultLabel != null) h += opt('', defaultLabel)
  // 목록에 없는 지금 값(직접 입력한 값·연결이 끊긴 모델)도 보이게
  if (cur && !known) h += opt(cur, cur)
  h += groups.map((g) => {
    const rows = g.models.map((m) => opt(groupValue(g, m), m)).join('')
    return g.id ? `<optgroup label="${esc(g.id)}${g.missing ? ' (키 없음)' : ''}">${rows}</optgroup>` : rows
  }).join('')
  if (custom) h += '<option value="__custom__">직접 입력…</option>'
  return h
}

/** 추론 `<option>` 들. 목록에 없는 값이면 기본 줄이 골라진다 */
function effortOptions({ efforts = MODEL_EFFORTS, value = '', defaultLabel = '기본' } = {}) {
  const cur = efforts.includes(value) ? value : ''
  return `<option value=""${cur ? '' : ' selected'}>${esc(defaultLabel)}</option>${efforts.map((e) => `<option value="${esc(e)}"${e === cur ? ' selected' : ''}>${esc(e)}</option>`).join('')}`
}

/** 팝업 메뉴(showMenu) 항목: provider 이름 줄 아래 모델들, 지금 값에 체크 */
function modelMenuEntries({ groups, value = '', run, empty = '고를 모델이 없습니다 — 설정에서 provider 를 연결하세요' }) {
  const list = groups.filter((g) => g.models.length)
  if (!list.length) return [{ hint: empty }]
  return list.flatMap((g, i) => [
    ...(i ? [{ sep: true }] : []),
    ...(g.id ? [{ hint: `${g.id}${g.missing ? ' (키 없음)' : ''}` }] : []),
    ...g.models.map((m) => {
      const v = groupValue(g, m)
      return { label: `${v === value ? '✓ ' : '\u2003'}${m}`, run: () => run(v) }
    }),
  ])
}

function effortMenuEntries({ efforts = MODEL_EFFORTS, value = '', run }) {
  return efforts.map((e) => ({ label: `${e === value ? '✓ ' : '\u2003'}${e}`, run: () => run(e) }))
}

/** '모델 ▾ 추론 ▾' 한 줄 — 기억해 둔 값이 목록에서 사라졌으면 기본으로 돌린다 */
function modelEffortFields({ providers, model = '', effort = '', efforts, modelDefault = '기본 모델', effortDefault = '기본' }) {
  return `<label class="small muted">모델 <select name="model">${modelOptions({ groups: modelGroups(providers), value: model, defaultLabel: modelDefault, keepUnknown: false })}</select></label>
    <label class="small muted">추론 <select name="effort">${effortOptions({ efforts: efforts || MODEL_EFFORTS, value: effort, defaultLabel: effortDefault })}</select></label>`
}
const SIDE_TABS = [['terminal', '터미널'], ['files', '탐색기'], ['git', 'Git'], ['browser', '브라우저']]

/** 제품 폴더: 구성이 여럿이면 그 공통 상위 폴더(모노레포 맨 위), 아니면 저장소 폴더 */
function productRootOf(p) {
  const paths = (p?.components || []).map((c) => c.path).filter(Boolean)
  if (paths.length > 1) {
    let parts = paths[0].split('/').filter(Boolean)
    for (const q of paths.slice(1)) {
      const o = q.split('/').filter(Boolean)
      let n = 0
      while (n < Math.min(parts.length, o.length) && parts[n] === o[n]) n++
      parts = parts.slice(0, n)
    }
    if (parts.length >= 3) return '/' + parts.join('/')
  }
  return p?.repo_exists ? p.repo_path : null
}

/** 스트림 응답 (SSE) 을 연다. 실패면 데몬이 준 이유로 던진다 */
async function openStream(method, path, body) {
  const init = { method, headers: { Authorization: `Bearer ${token}` } }
  if (body !== undefined) {
    init.headers['Content-Type'] = 'application/json'
    init.body = JSON.stringify(body)
  }
  let res
  try { res = await fetch(path, init) } catch { throw new ApiError('데몬에 연결하지 못했습니다') }
  if (!res.ok) {
    let msg = ''
    try { msg = (await res.json()).error } catch {}
    const e = new ApiError(msg || `요청 실패 (HTTP ${res.status})`)
    e.status = res.status
    throw e
  }
  return res
}

/** 채팅 스트림이 이만큼 조용하면 죽은 연결로 본다 (데몬은 15초마다 살아 있다는 신호를 보낸다) */
const SSE_IDLE = 45000

/** SSE 본문을 이벤트(이름, 데이터)로 나눠 넘긴다. `idle` 동안 아무것도 오지 않거나 `signal` 이 끊으면 던진다 */
async function readSse(res, onEvent, { idle = 0, signal } = {}) {
  const reader = res.body.getReader()
  const dec = new TextDecoder()
  let buf = ''
  let timer = null
  let broken = null
  const cut = (why) => { broken ??= new ApiError(why); reader.cancel().catch(() => {}) }
  const onAbort = () => cut('연결을 새로 맺습니다')
  if (signal?.aborted) onAbort()
  signal?.addEventListener('abort', onAbort, { once: true })
  try {
    for (;;) {
      if (idle) timer = setTimeout(() => cut('데몬에서 신호가 오지 않습니다'), idle)
      const { value, done } = await reader.read()
      clearTimeout(timer)
      if (broken) throw broken
      if (done) break
      buf += dec.decode(value, { stream: true })
      let i
      while ((i = buf.indexOf('\n\n')) >= 0) {
        const block = buf.slice(0, i)
        buf = buf.slice(i + 2)
        let name = 'message'
        const data = []
        for (const line of block.split('\n')) {
          if (line.startsWith('event:')) name = line.slice(6).trim()
          else if (line.startsWith('data:')) data.push(line.slice(5).replace(/^ /, ''))
        }
        if (data.length) onEvent(name, data.join('\n'))
      }
    }
  } finally {
    clearTimeout(timer)
    signal?.removeEventListener('abort', onAbort)
  }
}

/** 글자 수(n) 넘으면 자르고 … */
function clip(s, n) {
  const a = [...String(s)]
  return a.length > n ? a.slice(0, n).join('').trimEnd() + '…' : String(s)
}

/* 답 마크다운 (변경)
 * 변경 전 정책: 답은 인라인(코드·굵게·링크)만 꾸미고 나머지는 글 그대로 보였다 (제목·목록·표·코드 블록이 기호째 보임).
 * 변경 후 정책: 블록까지 그린다 — 제목·목록(체크 상자)·표·인용·구분선·코드 블록(언어 표시·복사)·그림(http·https·data 주소).
 *   ```html·```svg 블록은 응답이 끝나면 미리보기로 그린다 (sandbox iframe: 이 페이지·토큰에 닿지 못한다). 날 HTML 은 글로 보인다.
 *   xita 데스크탑 채팅과 같은 범위다.
 * 변경 이유: 답을 글로만 보이지 말고 형식을 갖춰 보이게 (소유자 2026-11-04).
 * 영향 범위: xita 웹 채팅의 답 표시. 대화 내용은 그대로. */
/* svg 원문을 담은 그림 주소 (새, 2026-12-25)
 * 변경 전 정책: 그림 주소는 빈칸이 없을 때만 그림으로 봤다. `![이름](data:image/svg+xml;utf8,<svg …>)` 처럼 svg 를 그대로
 *   적은 주소, 코드 블록 없이 적은 <svg>…</svg>, 목록 안에 들여 쓴 코드 블록은 원문이 글로 보였다.
 * 변경 후 정책: svg 를 그대로 적은 주소는 부호로 바꿔 <img> 로 그린다 (여러 줄이어도). 줄 처음의 <svg>…</svg> 는
 *   ```svg 블록과 같게, 목록 안에 들여 쓴 코드 블록은 목록 다음의 코드 블록으로 그린다. 닫히지 않은 svg 는 글 그대로 둔다.
 * 변경 이유: 답에 넣은 그림이 기호째 보였다 (소유자 2026-12-25).
 * 영향 범위: 채팅 답과 문서의 표시만. <img> 안의 svg 는 스크립트가 돌지 않고 바깥 자원도 읽지 못한다. */
const SVG_IMAGE = /!\[([^\]\n]*)\]\(\s*data:image\/svg\+xml[^,)<]*,\s*(&lt;svg[\s\S]*?&lt;\/svg&gt;)\s*\)/g
const BARE_SVG = /^\s*<svg[\s>]/

function svgUrl(svg) {
  // 색(%23)만 미리 부호로 바꿔 적은 것도 있다. 부호가 아닌 %(width="100%")면 그대로 쓴다
  let s = svg
  try { s = decodeURIComponent(svg) } catch { /* 그대로 */ }
  if (!/^<svg[^>]*\sxmlns=/.test(s)) s = s.replace('<svg', '<svg xmlns="http://www.w3.org/2000/svg"')
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(s)}`
}

/** `i` 줄에서 열린 svg 가 닫히는 줄. 닫히지 않으면 -1 */
function svgEnd(lines, i) {
  for (let k = i; k < lines.length; k++) if (lines[k].includes('</svg>')) return k
  return -1
}

function inlineMd(s) {
  const codes = [], images = []
  let h = esc(s).replace(/`([^`\n]+)`/g, (_, c) => `\u0000${codes.push(c) - 1}\u0000`)
  h = h
    .replace(SVG_IMAGE, (_, alt, svg) => `\u0001${images.push(`<img src="${svgUrl(unesc(svg))}" alt="${alt}" loading="lazy">`) - 1}\u0001`)
    .replace(/!\[([^\]\n]*)\]\(((?:https?:\/\/|data:image\/)[^)\s]+)\)/g, '<img src="$2" alt="$1" loading="lazy">')
    .replace(/\[([^\]\n]+)\]\((https?:\/\/[^)\s]+)\)/g, '<a href="$2" target="_blank" rel="noopener">$1</a>')
    .replace(/(^|[\s(])(https?:\/\/[^\s<)]+)/g, '$1<a href="$2" target="_blank" rel="noopener">$2</a>')
    .replace(/\*\*([^*\n]+)\*\*/g, '<strong>$1</strong>')
    .replace(/__([^_\n]+)__/g, '<strong>$1</strong>')
    .replace(/(^|[^*\w])\*([^*\n]+)\*(?!\*)/g, '$1<em>$2</em>')
    .replace(/~~([^~\n]+)~~/g, '<del>$1</del>')
  /* 답 속 파일 경로 (새, 2026-11-14)
   * 변경 전 정책: 백틱 코드는 글자로만 보였고 링크는 http(s) 만이었다.
   * 변경 후 정책: 백틱 안 글이 파일 경로(`src/a.ts`, `a.ts:42`, 절대 경로)면 누를 수 있게 한다. 누르면 오른쪽 사이드바
   *   탐색기에서 그 파일을 연다 (줄 번호가 있으면 그 줄 근처로). http(s) 링크는 그대로.
   * 변경 이유: 답에 적힌 위치를 바로 열어 보게 (2026-11-14).
   * 영향 범위: 답·표·목록의 인라인 코드 표시만. */
  return h.replace(/\u0000(\d+)\u0000/g, (_, i) => {
    const p = pathOf(codes[i])
    return p
      ? `<code class="md-path" data-path="${p.path}"${p.line ? ` data-line="${p.line}"` : ''} role="link" tabindex="0" title="탐색기에서 열기">${codes[i]}</code>`
      : `<code>${codes[i]}</code>`
  }).replace(/\u0001(\d+)\u0001/g, (_, i) => images[i])
}

const MD_PREVIEW = new Set(['html', 'svg'])

/* mermaid 다이어그램 틀 (새, 2026-11-18)
 * 변경 전 정책: 없음 — mermaid 는 코드 글자로만 보였다.
 * 변경 후 정책: 내장 자산(vendor/mermaid.min.js)을 sandbox iframe 안에서 불러 그려 넣는다. iframe 은 스크립트만 허용되고
 *   같은 출처 권한이 없어 부모 화면·저장소에 닿지 못한다. 그림 높이는 iframe 이 알려주는 값으로 맞춘다.
 * 변경 이유: 다이어그램을 채팅·문서에서 실제로 읽는다 (소유자 승인 2026-11-18).
 * 영향 범위: mermaid 블록의 표시만. 원문은 아래 '코드' 접기로 그대로 남는다. */
function mermaidFrame(code) {
  const doc = `<!doctype html><html><head><meta charset="utf-8"><style>
    body { margin: 0; padding: 8px; background: #fff; color: #111; font: 13px -apple-system, system-ui, sans-serif; }
    @media (prefers-color-scheme: dark) { body { background: #1b1b1f; color: #eee; } }
    svg { max-width: 100%; height: auto; }
    .err { color: #c0392b; white-space: pre-wrap; font-family: ui-monospace, monospace; font-size: 12px; }
  </style></head><body><pre class="mermaid">${esc(code)}</pre>
  <script src="vendor/mermaid.min.js"></script>
  <script>
    (async () => {
      const fit = (ok) => parent.postMessage({ xitaDiagram: document.body.scrollHeight, xitaDiagramOk: ok }, '*')
      let ok = true
      try {
        const dark = matchMedia('(prefers-color-scheme: dark)').matches
        mermaid.initialize({ startOnLoad: false, securityLevel: 'strict', theme: dark ? 'dark' : 'neutral' })
        /* 문법 검사와 그리기에 각각 시간 제한을 건다 (변경, 2026-11-19)
         * 변경 전 정책: mermaid.run 만 불렀다 — 깨진 문법에서 run 이 예외 없이 매달려 fit() 이 아예 안 불려
         *   부모 입장에서 다이어그램 상태가 영원히 없음(none) 이었다. iframe 은 sandbox 라 부모의 error 리스너도 못 잡는다.
         * 변경 후 정책: parse 선검사 → run 순서로 각각 타임아웃(10초) 안에 끝낸다. 어느 것이든 실패하거나 시간이 지나면
         *   반드시 fit(false) 로 '실패'를 보고한다 — 조용히 사라지는 경우가 없다.
         * 변경 이유: WebDiagramTest bad 케이스가 'none' (beta.34 원점 결함, 2026-11-19 재현).
         * 영향 범위: mermaid iframe 안. good 은 종전대로 그림, bad·매달림은 오류 문구 + fit(false). */
        const code = document.querySelector('.mermaid').textContent
        const inTime = (p, ms) => Promise.race([p, new Promise((_, rej) => setTimeout(() => rej(new Error('시간이 너무 오래 걸립니다')), ms))])
        await inTime(mermaid.parse(code), 10000)
        await inTime(mermaid.run({ querySelector: '.mermaid' }), 10000)
      } catch (e) {
        ok = false
        document.body.innerHTML = '<div class="err">다이어그램을 그리지 못했습니다\\n' + String(e && e.message || e) + '</div>'
      }
      fit(ok); setTimeout(() => fit(ok), 120)
    })()
  </script></body></html>`
  return `<iframe sandbox="allow-scripts" referrerpolicy="no-referrer" srcdoc="${esc(doc)}"></iframe>`
}

/* iframe 이 알려준 그림 높이로 틀 크기를 맞춘다 (숫자만 받고, 보낸 iframe 만 찾는다) */
window.addEventListener('message', (e) => {
  const h = e.data && e.data.xitaDiagram
  if (typeof h !== 'number' || !isFinite(h)) return
  for (const f of document.querySelectorAll('.md-diagram iframe')) {
    if (f.contentWindow === e.source) {
      f.style.height = Math.max(80, Math.min(900, h + 16)) + 'px'
      f.dataset.diagram = e.data.xitaDiagramOk ? 'ok' : 'error'
      break
    }
  }
})

/* 코드 문법 강조 (새, 2026-11-13) — 앱(ChatRendering.swift CodeHighlight)과 같은 규칙: 주석·문자열·숫자·예약어·타입(대문자로
 * 시작하는 이름). 닫힌 블록만 칠하고(응답 중 늘어나는 블록은 그대로), 모르는 언어거나 6만 자를 넘으면 색 없이 둔다. */
const HL_STR = String.raw`"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|\`(?:\\.|[^\`\\])*\``
const HL_NUM = String.raw`\b(?:0[xX][0-9a-fA-F_]+|\d[\d_]*(?:\.\d+)?(?:[eE][+-]?\d+)?)\b`
const HL_ID = '[A-Za-z_$][A-Za-z0-9_$]*'
const HL = (() => {
  const slash = String.raw`//[^\n]*|/\*[\s\S]*?\*/`
  const hash = String.raw`#[^\n]*`
  const fam = (comment, words, { ci = false, types = true } = {}) => ({
    src: `(${comment || '(?!)'})|(${HL_STR})|(${HL_NUM})|(${HL_ID})`, words: new Set(words.split(' ')), ci, types,
  })
  const swift = 'let var func if else guard return import struct class enum case switch default for in while repeat break continue protocol extension init deinit self Self nil true false try catch throw throws rethrows async await public private fileprivate internal open static final override where some any inout defer do is as typealias associatedtype weak unowned lazy mutating nonmutating get set willSet didSet subscript convenience required actor nonisolated'
  const rust = 'fn let mut pub use mod struct enum impl trait for in if else match loop while return self Self crate super as where async await move ref true false const static type dyn unsafe break continue extern'
  const js = 'const let var function return if else for while do switch case default break continue new this class extends import from export async await try catch finally throw typeof instanceof in of null undefined true false interface type enum implements readonly public private protected yield delete void as'
  const go = 'func package import var const type struct interface map chan go defer return if else for range switch case default break continue select nil true false fallthrough goto'
  const kotlin = 'fun val var class object interface if else when for while do return import package public private protected internal override open data sealed companion null true false this super new static final void try catch throw throws extends implements abstract enum'
  const c = 'int char float double void long short unsigned signed bool struct union enum typedef const static extern return if else for while do switch case default break continue sizeof true false nullptr NULL class public private protected virtual template typename namespace using new delete auto'
  const py = 'def class if elif else for while return import from as with try except finally raise pass break continue lambda yield None True False and or not in is global nonlocal async await self'
  const sh = 'if then else elif fi for in do done while until case esac function return export local echo cd exit set unset source alias sudo'
  const sql = 'select from where insert into values update set delete create table drop alter index join left right inner outer on group by order having limit as and or not null is in like distinct union all primary key foreign references default'
  const lit = 'true false null'
  const m = {}
  const put = (names, f) => { for (const n of names.split(' ')) m[n] = f }
  put('swift', fam(slash, swift))
  put('rust rs', fam(slash, rust))
  put('js javascript ts typescript jsx tsx mjs cjs vue', fam(slash, js))
  put('go golang', fam(slash, go))
  put('kotlin kt kts java scala dart', fam(slash, kotlin))
  put('c h cpp c++ cc hpp objc objective-c cs csharp', fam(slash, c))
  put('python py', fam(hash, py))
  put('sh bash zsh shell console terminal', fam(hash, sh, { types: false }))
  put('sql', fam('--[^\\n]*', sql, { ci: true, types: false }))
  put('json jsonc', fam('', lit, { types: false }))
  put('yaml yml toml ini', fam(hash, lit, { types: false }))
  return m
})()

/** 코드 → 강조한 HTML (모든 글은 esc 를 거친다) */
function hlCode(code, lang) {
  const f = HL[lang]
  if (!f || code.length > 60000) return esc(code)
  const re = new RegExp(f.src, 'g')
  let out = ''
  let at = 0
  let m
  while ((m = re.exec(code))) {
    let cls = ''
    if (m[1] != null) cls = 'c'
    else if (m[2] != null) cls = 's'
    else if (m[3] != null) cls = 'n'
    else if (f.words.has(f.ci ? m[4].toLowerCase() : m[4])) cls = 'k'
    else if (f.types && m[4].length > 1 && /^[A-Z]/.test(m[4])) cls = 't'
    if (!cls) continue
    out += `${esc(code.slice(at, m.index))}<span class="tk-${cls}">${esc(m[0])}</span>`
    at = m.index + m[0].length
  }
  return out + esc(code.slice(at))
}

/** 데몬에 넘기는 배포 요청 블록을 한 줄 글로 */
function shipLine(code, closed) {
  if (!closed) return '배포 요청을 적는 중…'
  let s
  try { s = JSON.parse(code) } catch { return '배포 요청을 읽지 못했습니다' }
  const want = [s?.push && !s?.deploy ? '푸시' : '', s?.listing ? '스토어 문구' : '', s?.deploy ? '푸시·앱 배포' : ''].filter(Boolean)
  return want.length ? `xita 에 맡긴 것: ${want.join(' · ')}` : 'xita 에 맡긴 배포 없음'
}

/** 블록 마크다운 → HTML. `preview` 면 ```html·```svg 를 미리보기로 (응답이 끝난 답만) */
function renderMd(src, opts) {
  return mdBlocks(String(src).replace(/\r\n?/g, '\n').split('\n'), 0, opts).map((b) => b.html).join('')
}

/* 블록 단위 마크다운 (새, 2026-11-14)
 * 변경 전 정책: 답은 renderMd 한 번으로 전체를 HTML 로 바꿨다. 응답 중에는 프레임마다 지금까지 온 답 전체를 다시 파싱해 통째로 바꿨다.
 * 변경 후 정책: 맨 위 블록마다 { start(시작 줄), html } 을 돌려준다. 블록이 시작될 때 파서 상태는 줄 번호뿐이라
 *   `from` 을 어느 블록 시작 줄로 주든 그 뒤는 전체를 파싱한 것과 같다 — 응답 중엔 끝이 정해진 블록은 두고 뒤쪽만 다시 그린다.
 *   블록의 끝은 다음 블록의 시작 줄과 그다음 줄로 정해지므로, 그 두 줄이 다 온 블록만 끝난 것으로 본다 (Workspace.paintLive).
 * 변경 이유: 긴 답일수록 스트리밍이 느려지던 문제 (2026-11-14).
 * 영향 범위: 답 마크다운 그리기. 결과 HTML 은 전과 같다. */
function mdBlocks(lines, from = 0, { preview = true, diagrams = false } = {}) {
  let at = from
  const out = { list: [], push(html) { this.list.push({ start: at, html }) } }
  let i = from
  const isTableSep = (l) => /^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$/.test(l)
  const cells = (l) => l.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim())
  const listRe = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/
  const blockStart = (l, next) => /^\s*(```|~~~)/.test(l) || BARE_SVG.test(l) || /^#{1,6}\s/.test(l) || /^\s*>/.test(l) || listRe.test(l)
    || /^\s*([-*_])(\s*\1){2,}\s*$/.test(l) || (l.includes('|') && next != null && isTableSep(next))
  while (i < lines.length) {
    const l = lines[i]
    if (!l.trim()) { i++; continue }
    at = i
    const fence = l.match(/^\s*(```|~~~)\s*([\w+-]*)/)
    if (fence) {
      const lang = fence[2].toLowerCase(), body = []
      i++
      while (i < lines.length && !lines[i].trim().startsWith(fence[1])) body.push(lines[i++])
      const closed = i < lines.length
      i++
      const code = body.join('\n')
      /* 배포 요청 블록 (새, 2026-12-23)
       * 변경 전 정책: 보고함 처리가 데몬에 넘기는 ```ship 블록이 대화에 JSON 원문으로 보였다.
       * 변경 후 정책: 무엇을 요청했는지 한 줄로만 보인다. 앱 Markdown.shipLine 과 같은 문구.
       * 변경 이유: 내부 지시문은 읽을 글이 아니다 (사용자 요청 2026-12-23).
       * 영향 범위: ship 블록의 표시만. 기록과 데몬이 읽는 내용은 그대로다. */
      if (lang === 'ship') { out.push(`<p class="small muted">${esc(shipLine(code, closed))}</p>`); continue }
      /* 코드블록 머리 (변경) — 복사는 눌렀다는 표시("복사됨")로 바꾸고, 셸 코드블록(sh·bash·zsh·console, "$ " 한 줄)엔
       *   실행 단추를 단다. 앱과 달리 웹은 브라우저라 로컬 셸을 직접 못 돌리므로, 누르면 "이 명령 실행해 줘"를
       *   에이전트에게 보내 도구 권한 규칙 안에서 돌게 한다 (소유자 2026-11-12). */
      const shellish = ['sh', 'bash', 'zsh', 'shell', 'console', 'terminal'].includes(lang) || (!lang && code.startsWith('$ '))
      const runnable = shellish && code.trim()
      const cmd = code.split('\n').map((l) => (l.startsWith('$ ') ? l.slice(2) : l)).join('\n').trim()
      const head = `<div class="md-code-head"><span>${esc(lang || 'code')}</span><span style="display:flex;gap:2px">${
        runnable ? `<button type="button" class="md-run" data-run="${esc(cmd).replace(/"/g, '&quot;')}" title="에이전트에게 이 명령 실행을 맡깁니다 (결과를 답으로 받습니다)">실행</button>` : ''
      }<button type="button" class="md-copy" title="복사">복사</button></span></div>`
      /* mermaid 미리보기 (새, 2026-11-18)
       * 변경 전 정책: 미리보기는 html·svg 뿐이고, 응답이 끝난 채팅에서만 켜졌다. mermaid 는 코드 글자로만 보였다.
       * 변경 후 정책: mermaid 는 닫힌 블록이면 다이어그램으로 그린다. 내장한 vendor/mermaid.min.js 를 sandbox iframe 에서
       *   불러 쓰고(외부 네트워크 없음), 문서 화면처럼 미리보기를 끈 곳에서도 diagrams 옵션으로 다이어그램만 켤 수 있다.
       * 변경 이유: 도메인맵·설계 설명에 다이어그램을 실제로 쓴다 (소유자 승인 2026-11-18).
       * 영향 범위: 채팅 답과 문서 화면의 mermaid 블록. html·svg 미리보기 조건은 그대로다. */
      if (closed && lang === 'mermaid' && (preview || diagrams)) {
        out.push(`<div class="md-code md-preview md-diagram">${head}${mermaidFrame(code)}<details><summary>코드</summary><pre><code>${esc(code)}</code></pre></details></div>`)
      } else if (preview && closed && MD_PREVIEW.has(lang)) {
        const doc = lang === 'svg' ? `<!doctype html><html style="height:100%"><body style="margin:0;height:100%;display:grid;place-items:center">${code}</body></html>` : code
        out.push(`<div class="md-code md-preview">${head}<iframe sandbox="allow-scripts" referrerpolicy="no-referrer" srcdoc="${esc(doc)}"></iframe><details><summary>코드</summary><pre><code>${esc(code)}</code></pre></details></div>`)
      } else {
        out.push(`<div class="md-code">${head}<pre><code>${closed ? hlCode(code, lang) : esc(code)}</code></pre></div>`)
      }
      continue
    }
    if (BARE_SVG.test(l)) {
      const end = svgEnd(lines, i)
      if (end >= 0) {
        out.push(renderMd(['```svg', ...lines.slice(i, end + 1), '```'].join('\n'), { preview }))
        i = end + 1
        continue
      }
    }
    const hd = l.match(/^(#{1,6})\s+(.*)$/)
    if (hd) { out.push(`<h${hd[1].length + 2 > 6 ? 6 : hd[1].length + 2} class="md-h">${inlineMd(hd[2].replace(/\s#+\s*$/, ''))}</h${hd[1].length + 2 > 6 ? 6 : hd[1].length + 2}>`); i++; continue }
    if (/^\s*([-*_])(\s*\1){2,}\s*$/.test(l)) { out.push('<hr>'); i++; continue }
    if (l.includes('|') && i + 1 < lines.length && isTableSep(lines[i + 1])) {
      const head = cells(l), align = cells(lines[i + 1]).map((c) => (c.startsWith(':') && c.endsWith(':') ? 'center' : c.endsWith(':') ? 'right' : ''))
      i += 2
      const rows = []
      while (i < lines.length && lines[i].includes('|') && lines[i].trim()) rows.push(cells(lines[i++]))
      const td = (tag, c, k) => `<${tag}${align[k] ? ` style="text-align:${align[k]}"` : ''}>${inlineMd(c)}</${tag}>`
      out.push(`<div class="md-table"><table><thead><tr>${head.map((c, k) => td('th', c, k)).join('')}</tr></thead><tbody>${rows.map((r) => `<tr>${head.map((_, k) => td('td', r[k] ?? '', k)).join('')}</tr>`).join('')}</tbody></table></div>`)
      continue
    }
    if (/^\s*>/.test(l)) {
      const q = []
      while (i < lines.length && /^\s*>/.test(lines[i])) q.push(lines[i++].replace(/^\s*>\s?/, ''))
      out.push(`<blockquote>${renderMd(q.join('\n'), { preview })}</blockquote>`)
      continue
    }
    if (listRe.test(l)) {
      // 들여쓰기로 겹친 목록
      const stack = []
      let html = ''
      while (i < lines.length && (listRe.test(lines[i]) || (/^\s{2,}\S/.test(lines[i]) && !/^\s*(```|~~~)/.test(lines[i]) && stack.length))) {
        const m = lines[i].match(listRe)
        if (!m) { html = html.replace(/<\/li>$/, `<br>${inlineMd(lines[i].trim())}</li>`); i++; continue }
        const depth = m[1].replace(/\t/g, '  ').length, ordered = /\d/.test(m[2])
        const tag = ordered ? 'ol' : 'ul'
        const close = () => { const t = stack.pop(); html += `</${t.tag}>${t.inLi ? '</li>' : ''}` }
        while (stack.length && depth < stack[stack.length - 1].depth) close()
        // 같은 깊이에서 번호 목록 ↔ 글머리 목록이 바뀌면 새 목록
        if (stack.length && depth === stack[stack.length - 1].depth && stack[stack.length - 1].tag !== tag) close()
        if (!stack.length || depth > stack[stack.length - 1].depth) {
          const start = ordered && parseInt(m[2], 10) !== 1 ? ` start="${parseInt(m[2], 10)}"` : ''
          // 겹친 목록은 바로 앞 항목(li) 안에 넣는다
          const inLi = stack.length > 0 && html.endsWith('</li>')
          if (inLi) html = html.slice(0, -5)
          html += `<${tag}${start}>`
          stack.push({ depth, tag, inLi })
        }
        const task = m[3].match(/^\[([ xX])\]\s+(.*)$/)
        html += task
          ? `<li class="md-task"><input type="checkbox" disabled${task[1] !== ' ' ? ' checked' : ''}> ${inlineMd(task[2])}</li>`
          : `<li>${inlineMd(m[3])}</li>`
        i++
      }
      while (stack.length) { const t = stack.pop(); html += `</${t.tag}>${t.inLi ? '</li>' : ''}` }
      out.push(html)
      continue
    }
    const para = []
    while (i < lines.length && lines[i].trim() && !(para.length && blockStart(lines[i], lines[i + 1]))) {
      // 여러 줄에 걸친 svg 주소는 한 줄로 모은다
      const end = /\(\s*data:image\/svg\+xml[^,)<]*,\s*<svg[\s>]/.test(lines[i]) ? svgEnd(lines, i) : i
      para.push(lines.slice(i, Math.max(i, end) + 1).join('\n'))
      i = Math.max(i, end) + 1
    }
    out.push(`<p>${para.map(inlineMd).join('<br>')}</p>`)
  }
  return out.list
}

const shortNum = (n) => (n >= 1e6 ? (n / 1e6).toFixed(1) + 'M' : n >= 1000 ? Math.floor(n / 1000) + 'K' : String(n || 0))

let scriptLoads = {}
/** 이 페이지를 받을 때의 데몬 릴리스 (바뀌면 채팅이 새로고침 안내를 띄운다 — checkRelease) */
let bootRelease = null
fetch('/health').then((r) => r.json()).then((h) => { bootRelease ??= h?.release || h?.version || null }).catch(() => {})
function loadScript(src) {
  scriptLoads[src] ||= new Promise((ok, fail) => {
    const s = Object.assign(document.createElement('script'), { src, onload: ok, onerror: () => fail(new Error(`${src} 를 읽지 못했습니다`)) })
    document.head.appendChild(s)
  })
  return scriptLoads[src]
}
async function loadXterm() {
  if (!document.getElementById('xterm-css')) {
    document.head.appendChild(Object.assign(document.createElement('link'), { id: 'xterm-css', rel: 'stylesheet', href: 'vendor/xterm.css' }))
  }
  await loadScript('vendor/xterm.js')
  await loadScript('vendor/addon-fit.js')
}

/** 메시지 끝에 붙인 파일 경로 (작업 폴더 기준) */
function withFiles(input, files) {
  if (!files.length) return input
  return `${input}\n\n첨부 파일 (작업 폴더 기준 경로, 읽어서 참고):\n${files.map((f) => `- ${f.path}`).join('\n')}`
}

const fileSize = (n) => (n >= 1048576 ? `${(n / 1048576).toFixed(1)}MB` : n >= 1024 ? `${Math.round(n / 1024)}KB` : `${n || 0}B`)

/* 입력창 ↑↓ 이전 메시지 (새)
 * 변경 전 정책: 입력창의 ↑↓ 는 커서만 옮겼다. 보냈던 말을 다시 쓰려면 대화에서 '다시 쓰기'를 눌러야 했다.
 * 변경 후 정책: ↑ 는 캐럿이 첫 줄(앞에 줄바꿈 없음, 빈 칸 포함)일 때 이전에 보낸 내 말로 바꾸고 계속 누르면 더 이전으로,
 *   ↓ 는 기록을 보는 중이고 캐럿이 마지막 줄일 때 더 최근 말로, 맨 끝을 지나면 처음 ↑ 할 때 쓰던 글로 돌아간다. 캐럿은 글 끝.
 *   기록은 지금 대화의 내 말(대화를 열면 transcript 로 다시 만들어져 지난 기록도 포함) — 그림 꼬리(\n[그림 N장])는 떼고,
 *   바로 앞과 같은 말은 하나로, 빈 말은 뺀다. 불러온 글을 고치면 기록 보기는 끝나고(글은 남고, 다음 ↑ 는 처음부터), 보내면 처음으로.
 * 변경 이유: 입력창에서 ↑/↓ 로 이전에 보낸 메시지를 불러오게 (소유자 2026-11-13). 데스크톱 앱 InputRecall 과 같은 규칙.
 * 영향 범위: xita 웹 채팅 입력창의 ↑↓ (첫 줄·마지막 줄, 조합 중이 아닐 때만). 여러 줄 글 안의 줄 이동은 그대로. */
class InputRecall {
  constructor() { this.reset() }
  reset() { this.index = null; this.draft = ''; this.shown = null }
  static entries(sent) {
    const out = []
    for (const s of sent) {
      const t = String(s ?? '').replace(/\n\[그림 \d+장\]$/, '')
      if (!t.trim() || out[out.length - 1] === t) continue
      out.push(t)
    }
    return out
  }
  // 입력창 글이 넣어 준 글과 다르면(고쳤으면) 기록 보기를 끝낸다
  sync(current) { if (this.index != null && current !== this.shown) this.reset() }
  /** ↑: 한 칸 더 이전 말 (맨 처음이면 그대로). 기록이 없으면 null */
  older(current, entries) {
    this.sync(current)
    if (!entries.length) return null
    let i
    if (this.index != null) i = Math.max(Math.min(this.index, entries.length) - 1, 0)
    else { this.draft = current; i = entries.length - 1 }
    this.index = i
    this.shown = entries[i]
    return entries[i]
  }
  /** ↓: 더 최근 말, 맨 끝을 지나면 처음 쓰던 글. 기록을 보고 있지 않으면 null */
  newer(current, entries) {
    this.sync(current)
    if (this.index == null) return null
    if (this.index + 1 < entries.length) { this.index += 1; this.shown = entries[this.index]; return this.shown }
    const back = this.draft
    this.reset()
    return back
  }
}

/** 도구 실행 확인 선택지 — 번호 고정 (xita cli·데스크톱 앱과 같은 문구). 심각한 작업은 3번을 숨기고, 처음 보는 주소는 3번부터 고른다 */
const APPROVAL_CHOICES = [
  [1, '예, 이번만', 'allow'],
  [2, '예, 이 세션 동안 같은 종류는 묻지 않기', 'always'],
  [3, '예, 앞으로 항상 묻지 않기', 'remember'],
  [4, '아니요', 'deny'],
  [5, '아니요, 다르게 하라고 말하기', 'deny'],
]
const approvalSevere = (summary) => String(summary || '').startsWith('⚠ 다시 확인')
const approvalNewHost = (summary) => String(summary || '').startsWith('⚠ 처음 보는 주소')
const approvalChoices = (summary) => APPROVAL_CHOICES.filter(([n]) => !(approvalSevere(summary) && n === 3))
/** 다시 묻는 작업의 요약을 판정 이유·왜·감지 줄(head)과 나머지(body)로 나눈다 */
function approvalSplit(summary) {
  const s = String(summary || '')
  if (!approvalSevere(s) && !approvalNewHost(s)) return { head: [], body: s }
  const lines = s.split('\n')
  const head = [lines.shift()]
  while (/^(왜|감지):/.test(lines[0] ?? '')) head.push(lines.shift())
  return { head, body: lines.join('\n') }
}
/** 글자 속 백틱 부분은 코드 모양으로 (나머지는 escape) — 승인 범위 글자 */
const codeSpans = (s) => esc(s).replace(/`([^`\n]+)`/g, '<code>$1</code>')

/** `ask_user` 호출 인자 → 질문들. 하네스(questions.rs parse)와 같은 규칙: 질문 1–4, 선택지 2–4, label 이 비지 않고 겹치지 않음. 아니면 null */
function parseAsk(raw) {
  let v
  try { v = JSON.parse(raw) } catch { return null }
  const qs = Array.isArray(v?.questions) ? v.questions : []
  if (qs.length < 1 || qs.length > 4) return null
  const out = []
  for (const q of qs) {
    const question = String(q?.question ?? '').trim()
    const options = (Array.isArray(q?.options) ? q.options : []).map((o) => ({ label: String(o?.label ?? '').trim(), description: String(o?.description ?? '').trim(), recommended: o?.recommended === true }))
    if (!question || options.length < 2 || options.length > 4 || options.some((o) => !o.label)) return null
    if (new Set(options.map((o) => o.label)).size !== options.length) return null
    out.push({ question, header: String(q?.header ?? '').trim(), options, multi: q?.multi_select === true })
  }
  return out
}

/** 답한 뒤 대화에 남길 한 줄: 질문마다 고른 것(또는 직접 쓴 말)을 " / " 로, 60자까지 (xita cli·데스크탑과 같다) */
const askSummary = (answers) => clip(answers.map((a) => (a.selected?.length ? a.selected.join(', ') : a.text || '')).filter(Boolean).join(' / '), 60)

/** 답한 뒤 대화에 남길 말 (xita cli 와 같은 문구) */
function approvalMark(decision, note) {
  if (decision === 'allow') return '허용 (이번만)'
  if (decision === 'always') return '이 세션 동안 같은 종류 허용'
  if (decision === 'remember') return '앞으로 항상 허용 (/permissions 로 해제)'
  if (decision !== 'deny') return decision
  if (!note) return '거절'
  const chars = [...note]
  return `거절 · 다르게: ${chars.length > 60 ? `${chars.slice(0, 60).join('')}…` : note}`
}

class Workspace {
  constructor(id, root) {
    this.id = id
    this.root = root
    this.sessions = []
    this.sid = null
    this.status = {}
    this.models = []
    this.items = []
    this.busy = false
    this.approvals = []
    // 에이전트의 질문 (ask_user) 과 도착 순번 — 확인 카드와 질문 카드는 먼저 온 것부터 보인다
    this.questions = []
    this.cardSeq = 0
    // 도구 실행 확인 카드: 강조된 번호 · 5번 메모 칸 글(null = 목록) · 답을 못 보낸 오류 {id, message} · 보내는 중
    this.apPick = 1
    this.apNote = null
    this.apErr = null
    this.apSending = false
    // ↑↓ 이전 메시지 보기 상태
    this.recall = new InputRecall()
    this.images = []
    // 붙인 파일 (그림이 아닌 것): 데몬이 작업 폴더 `.xita/attachments/` 에 저장한 경로
    this.files = []
    // 응답 중에 보낸 말: 기본은 queue, 대기열의 '즉시' 는 steer(지금 턴에 끼워 넣고 반영되면 뺀다)
    this.steering = []
    /* 대기열은 데몬이 가진다 (변경, 2026-12-21)
     * 변경 전 정책: 응답 중에 보낸 말을 `queued` 에 페이지 메모리로 쌓아 두고, 화면이 턴 끝을 받으면(`afterTurn`) 차례로 보냈다.
     *   탭이 숨거나 다른 메뉴로 가면 끝을 못 받아 대기열이 실행되지 않았다.
     * 변경 후 정책: 응답 중에 보낸 말은 바로 데몬에 보낸다(`POST /turn` 이 202 로 대기열에 넣는다). `queued` 는 데몬 대기열의 거울로,
     *   `queue` 지켜보기 이벤트로 맞춘다 — 턴이 끝나면 데몬이 순서대로 돌린다. 카드의 빼기·고치기·지금 반영·계속·비우기는 `POST /queue` 로 한다.
     *   취소·오류로 턴이 끝나면 데몬이 대기열을 멈추고(`held`) 알린다 — '계속'을 눌러야 진행한다.
     * 변경 이유: 페이지가 숨어도 작업이 끝나면 다음 메시지가 자동으로 실행되게 (소유자 2026-12-21).
     * 영향 범위: xita 웹 채팅의 대기열. steer 는 그대로. */
    this.queued = []
    // 데몬이 대기열을 멈춰 둔 상태(앞 턴이 취소·오류로 끝남)
    this.queueHeld = false
    this.qseq = 0
    // 이 화면 id: 턴에 실어 보내 지켜보기 스트림에서 자기 턴을 거른다
    this.origin = crypto.randomUUID?.() || `${Date.now()}-${Math.random().toString(36).slice(2)}`
    this.watching = false
    this.lastReason = ''
    this.suggestion = null
    this.tab = 'terminal'
    /* 사이드바 기본 안 열림 (변경, 2026-11-27) — 대화 진입 시 오른쪽 사이드바는 닫힌 채로 시작하고, 필요하면 단추로 연다.
     * 변경 전 정책: 넓은 창(>860px)이면 사이드바가 기본으로 열려 대화 칸을 눌렀다. */
    this.sideOpen = false
    this.sideWidth = 440
    this.started = false
    // 스크롤 따라가기 — 사람의 스크롤 입력(휠·터치·키·스크롤바)으로만 바뀐다. 코드가 내린 스크롤은 바꾸지 않는다
    this.follow = true
    this.userScrollAt = 0
    // 긴 붙여넣기 토큰의 원문 [{ n, text }]
    this.pastes = []
    this.pasteSeq = 0
    // 지금 쌓는 턴 과정 상자 · 그 구간이 시작된 시각 (내 말을 넣은 때)
    this.box = null
    this.segStart = null
    // 데몬 연결 · 내 턴 스트림이 끊겨 지켜보기로 이어 받는 중
    this.conn = true
    this.adoptOwn = false
    this.ownStream = null // 읽는 중인 내 턴 스트림 (AbortController)
    this.refreshing = false
    this.turnErr = false
    // 자동완성: 명령 후보 · 열린 팝업 · 폴더 목록 캐시
    this.cmds = []
    this.comp = null
    this.dirCache = new Map()
    // 사이드바를 사람이 직접 열었는가 (대화 폭이 좁아져도 닫지 않는다)
    this.sideUser = false
    this.el = document.createElement('div')
    this.el.className = 'ws'
    this.el.innerHTML = `
      <div class="ws-top">
        <div class="ptype ws-icon"></div><h2 class="ws-name ellipsis"></h2>
        ${modeSwitch(id, 'chat')}
        <span class="spacer"></span>
        <button class="icon-btn" data-ws="side" title="오른쪽 사이드바 (터미널 · 탐색기 · Git · 브라우저)" aria-label="사이드바">${icon('sidebar', '')}</button>
      </div>
      <div class="ws-body">
        <section class="ws-chat">
          <div class="ws-head">
            <button class="btn ghost sm ws-title" data-ws="sessions" title="이 폴더의 대화"></button>
            <button class="btn ghost sm" data-ws="new" title="새 대화">새 대화</button>
            <span class="spacer"></span>
            <button type="button" class="icon-btn sm" data-ws="refresh" title="이 대화 새로고침 (작업은 멈추지 않습니다)" aria-label="이 대화 새로고침">${icon('refresh', '')}</button>
            <button type="button" class="icon-btn sm ws-more" data-ws="more" title="대화 메뉴 (전체 복사 · 이름 바꾸기 · 갈라치기)" aria-label="대화 메뉴">⋯</button>
          </div>
          <!-- 제안 막대 — 보고함 제안의 대화를 보고 있으면 그 제안을 바로 처리·할 일로·삭제 (renderDeskBar) -->
          <div class="ws-desk" hidden></div>
          <div class="ws-logwrap">
            <div class="ws-log"><div class="ws-placeholder muted"></div></div>
            <button type="button" class="icon-btn ws-jump" data-ws="jump" title="최신 응답으로" aria-label="최신 응답으로" hidden>${icon('down', '')}</button>
            <!-- 미니맵 — 대화에만 표시(도구 출력 제외), 누르면 그 메시지로 간다 (앱과 같은 것) -->
            <div class="ws-map" hidden></div>
            <!-- 연결 표시 — 데몬과 끊기면 위 가운데에 뜬다. 누름을 막지 않는다 -->
            <div class="ws-conn" role="status" hidden>데몬 연결이 끊겼습니다 · 다시 연결하는 중…</div>
            <!-- 기록을 다시 그리는 동안 위 가운데에 뜬다 (rebuild) — 그동안 화면이 비어 멈춘 것처럼 보이지 않게 -->
            <div class="ws-loading" role="status" hidden><span class="ws-dots"><i></i><i></i><i></i></span><span>대화 불러오는 중…</span></div>
            <div class="ws-stale" role="status" hidden>xita 가 새 버전으로 업데이트됐습니다 · <button type="button" class="ws-stale-reload" data-reload>새로고침</button></div>
            <!-- 고른 글 인용 — 대화에서 글을 고르면 그 옆에 뜬다 -->
            <button type="button" class="ws-quote" hidden>입력창에 인용</button>
          </div>
          <div class="ws-owner" hidden></div>
          <div class="ws-queue" hidden></div>
          <div class="ws-attach" hidden></div>
          <!-- 다음 말 제안 (CLI 와 같은 것) — 마지막 응답 뒤 보이고, 누르면 입력창에만 채워진다(보내지 않는다) -->
          <div class="ws-suggest" hidden></div>
          <!-- 도구 실행 확인 카드 — 요청이 있으면 입력창(.ws-input)을 숨기고 그 자리에 뜬다. 쓰던 글은 입력창에 그대로 남는다 -->
          <!-- 질문 카드 — 에이전트가 ask_user 로 물으면 입력창 자리에 뜬다 (renderQuestion). 확인 카드와 같은 모양, 먼저 온 것부터 -->
          <div class="ws-qcard" tabindex="-1" role="dialog" aria-label="에이전트의 질문" hidden></div>
          <div class="ws-approval" tabindex="-1" role="dialog" aria-label="도구 실행 확인" hidden></div>
          <form class="ws-input">
            <!-- 입력창 (한 상자) — 위 칸: 첨부·글·멈춤·보내기, 아래 칸: 모드·모델·추론·브랜치. 데스크톱 앱 입력창과 같은 배치.
                 변경 전 정책: 첨부·글·멈춤·보내기가 한 줄이고 모드·모델·추론은 입력창 아래 별도 줄, 브랜치는 맨 아래 상태 줄에 있었다. 글칸은 기본 3줄이었다.
                 변경 후 정책: 모두 한 상자 안에. 글칸은 기본 한 줄 — 개행하면 위로 자라고 8줄 위로는 스크롤한다 (소유자 2026-11-12). -->
            <div class="ws-input-box">
              <!-- / 명령 · @경로 자동완성 (↑↓ 고르기 · Tab·↩ 넣기 · Esc 닫기) -->
              <div class="ws-complete" role="listbox" aria-label="자동완성" hidden></div>
              <div class="ws-input-row">
                <button type="button" class="icon-btn" data-ws="clip" title="파일 첨부 (붙여넣기 · 끌어 놓기도 된다)" aria-label="파일 첨부">${icon('clip', '')}</button>
                <textarea rows="1" placeholder="메시지 · / 명령 · @경로 (↩ 줄바꿈 · ⌘↩ 보내기)" title="↩ 줄바꿈 · ⌘↩ 보내기"></textarea>
                <button type="button" class="icon-btn stop" data-ws="stop" title="응답 멈추기 (Esc)" aria-label="응답 멈추기" hidden>${icon('stop', '')}</button>
                <button type="submit" class="ws-send" data-role="send" title="보내기 (⌘↩)" aria-label="보내기">${icon('up', '')}</button>
              </div>
              <div class="ws-input-foot">
                <button type="button" class="btn ghost sm" data-ws="mode" title="도구 권한 (/mode)"></button>
                <button type="button" class="btn ghost sm" data-ws="model" title="모델 바꾸기 (/models)"></button>
                <button type="button" class="btn ghost sm ws-effort" data-ws="effort" title="추론 강도 (/effort)"></button>
                <span class="ws-input-branch"></span>
              </div>
            </div>
            <input type="file" multiple hidden>
          </form>
          <div class="ws-status small"></div>
        </section>
        <div class="ws-grip" title="끌어서 폭 조절"></div>
        <aside class="ws-side">
          <div class="ws-side-tabs segmented">${SIDE_TABS.map(([k, l]) => `<button data-side="${k}">${l}</button>`).join('')}</div>
          <div class="ws-pane" data-pane="terminal"></div>
          <div class="ws-pane" data-pane="files"></div>
          <div class="ws-pane" data-pane="git"></div>
          <div class="ws-pane" data-pane="browser"></div>
        </aside>
      </div>`
    this.log = this.el.querySelector('.ws-log')
    /* 최하단 이동 (새)
     * 변경 전 정책: 위로 올려 읽다가 최신 응답으로 돌아갈 단추가 없었고, 다른 메뉴에서 돌아오면 보던 위치 그대로였다.
     * 변경 후 정책: 맨 아래에서 벗어나면 대화 위에 ↓ 단추가 뜨고 누르면 맨 아래로 간다. 채팅에 들어올 때마다 맨 아래(최신 응답)로 간다.
     * 변경 이유: 들어오면 최신 응답부터 보이게, 올려 보다가 바로 돌아오게 (소유자 2026-11-03).
     * 영향 범위: xita 웹 제품 채팅의 스크롤만. */
    this.jump = this.el.querySelector('.ws-jump')
    /* 스크롤 따라가기 (변경, 2026-11-14)
     * 변경 전 정책: 새 글이 올 때마다 그 순간 바닥에서 80px 안이면 내렸다. 코드가 스크롤을 바꾼 것(대화 다시 읽기·주기 갱신)과
     *   사람이 올려 읽는 것을 가리지 않아, 읽던 자리가 바닥으로 튀기도 했다.
     * 변경 후 정책: '따라가기'(follow)를 상태로 둔다. 휠·터치·키·스크롤바를 쓴 뒤 0.5초 안에 생긴 스크롤만 이 상태를 바꾼다
     *   (바닥 48px 안이면 따라가기). 따라가기가 꺼져 있으면 새 글이 와도 읽던 자리를 두고, ↓ 단추를 누르거나 바닥까지 내리면 다시 켠다.
     * 변경 이유: 위로 올려 읽는 중에 화면이 끌려 내려가지 않게 (2026-11-14).
     * 영향 범위: xita 웹 채팅 대화 영역의 스크롤. */
    const mark = () => { this.userScrollAt = performance.now() }
    for (const name of ['wheel', 'touchmove', 'touchend', 'keydown', 'pointerdown']) this.log.addEventListener(name, mark, { passive: true })
    this.log.addEventListener('pointermove', (e) => { if (e.buttons) mark() }, { passive: true })
    // 손가락이 닿아 있는 동안은 자동으로 내리지 않는다 (followDown 주석, 2026-12-20)
    this.log.addEventListener('touchstart', () => { this.touching = true; mark() }, { passive: true })
    for (const name of ['touchend', 'touchcancel']) this.log.addEventListener(name, () => { this.touching = false; mark() }, { passive: true })
    /* 따라가기 끄기는 '사람이 위로 올렸는가'로 (변경, 2026-12-20)
     * 변경 전 정책: 사람 입력 뒤 500ms 안의 스크롤이면 바닥 여부로 따라가기를 정하되, 코드가 내린 스크롤(toBottom) 뒤 150ms 안이면
     *   사람 스크롤로 보지 않았다. 작업 중엔 답·추론·서브에이전트 진행이 쉬지 않고 와 toBottom 이 매 프레임 그 시각을 새로 써서,
     *   사람이 올린 스크롤까지 늘 코드 스크롤로 오인됐다 — 따라가기가 꺼지지 않고 바로 바닥으로 끌려 내려갔다.
     * 변경 후 정책: 사람 입력 뒤 500ms 안의 스크롤에서 바닥(48px 안)이면 켜고, 아니면 끈다 — 코드가 막 내린 스크롤(150ms 안)이라도
     *   위로 올라갔으면(scrollTop 감소) 사람 스크롤로 보고 끈다. 코드가 내리는 스크롤은 위로 가지 않으므로 오인이 없다.
     *   사람 입력 직후엔 새 글이 와도 내리지 않는다(followDown).
     * 변경 이유: 작업 중 스크롤이 맨 아래에 고정돼 위 내역을 볼 수 없음 (소유자 2026-12-20).
     * 영향 범위: xita 웹 채팅 대화 영역의 따라가기 켜고 끄기. 따라가기가 켜져 있을 때 새 글에 내려가는 동작은 그대로. */
    this.lastTop = 0
    this.log.addEventListener('scroll', () => {
      const top = this.log.scrollTop
      const up = top < this.lastTop - 1
      this.lastTop = top
      if (this.touching || performance.now() - this.userScrollAt < 500) {
        // 코드가 막 내린 스크롤(150ms 안)이면 위로 올라간 때만 사람 스크롤로 본다
        const auto = performance.now() - (this.autoScrollAt || 0) < 150
        if (this.atBottom()) { this.follow = true; this.log.classList.remove('reading') }
        else if (up || !auto) { this.stopFollow(); if (this.bottomFrame) { cancelAnimationFrame(this.bottomFrame); this.bottomFrame = 0 } }
      }
      this.jump.hidden = this.follow
      this.hideQuote()
    }, { passive: true })
    this.input = this.el.querySelector('textarea')
    this.el.querySelector('.ws-placeholder').textContent = root
      ? `${productName(id)} 저장소에서 일합니다. 무엇을 할까요? 자연어로 말하거나 / 로 명령을 씁니다.`
      : '이 제품에 저장소 폴더가 없어 기본 폴더에서 대화합니다. 정보 탭에서 저장소를 정하면 그 폴더에서 일합니다.'
    this.bind()
    this.layout()
    // 처음부터 글이 없으면 보내기를 비활성해 둔다
    this.updateSend()
    // 대화 칸 폭은 창 크기가 바뀔 때 달라진다 — ResizeObserver 를 더 달지 않는다(안의 터미널 관찰과 겹치면 브라우저가 알림을 못 넘긴다)
    addEventListener('resize', () => {
      if (this.sideFrame) return
      this.sideFrame = requestAnimationFrame(() => { this.sideFrame = 0; this.autoSide(); this.renderMap() })
    })
  }

  /* 사이드바 자동 접기 (새, 2026-11-14)
   * 변경 전 정책: 오른쪽 사이드바는 창 폭이 860px 넘으면 처음부터 열고, 창을 줄여도 그대로였다 (대화 칸이 아주 좁아질 수 있었다).
   * 변경 후 정책: 창 폭이 아니라 대화 칸 폭으로 본다 — 저절로 열린 사이드바는 대화 칸이 480px 밑으로 좁아지면 접는다.
   *   사람이 직접 연 사이드바는 접지 않는다.
   * 변경 이유: 좁은 창에서 대화가 눌리지 않게 (2026-11-14).
   * 영향 범위: xita 웹 제품 채팅의 사이드바 열림. 860px 이하 화면(덮는 사이드바)은 그대로. */
  autoSide() {
    if (!this.sideOpen || this.sideUser || innerWidth <= 860) return
    const w = this.el.querySelector('.ws-body').clientWidth - this.sideWidth - 6
    if (w > 0 && w < 480) { this.sideOpen = false; this.layout() }
  }

  // ---- 화면 묶기 ----

  bind() {
    const el = this.el
    el.addEventListener('click', (ev) => {
      const b = ev.target.closest('[data-ws]')
      if (b) {
        ev.stopPropagation()
        // 이 단추가 연 메뉴·상자면 닫기만 한다 (토글)
        const again = menuOpenFor(b)
        closeMenu()
        if (!again) guard(() => this.action(b.dataset.ws, b))
        return
      }
      const s = ev.target.closest('[data-side]')
      if (s) { this.tab = s.dataset.side; this.layout(); return }
      if (ev.target.closest('[data-reload]')) { location.reload(); return }
      const ap = ev.target.closest('[data-ap-pick]')
      if (ap) { this.approvalChoose(Number(ap.dataset.apPick)); return }
      const qa = ev.target.closest('[data-q-act]')
      if (qa) { const q = this.frontQuestion(); if (q) this.qAct(q, qa.dataset.qAct); return }
      const qp = ev.target.closest('[data-q-pick]')
      if (qp) { const q = this.frontQuestion(); if (q) this.qClick(q, Number(qp.dataset.qPick)); return }
      const rm = ev.target.closest('[data-unattach]')
      if (rm) { this.images.splice(Number(rm.dataset.unattach), 1); this.renderAttach(); return }
      const rf = ev.target.closest('[data-unfile]')
      if (rf) { this.files.splice(Number(rf.dataset.unfile), 1); this.renderAttach(); return }
      const q = ev.target.closest('[data-q]')
      if (q) guard(() => this.queueAction(q.dataset.q, Number(q.dataset.id)))
      // 줄 단추 — 복사(내 말·답 원문) · 다시 쓰기(내 말을 입력창에 채운다, 보내지 않는다). 앱 ChatRow 와 같다
      const act = ev.target.closest('[data-msg-act]')
      if (act) {
        const it = this.items.find((x) => x.node === act.closest('.msg'))
        if (!it) return
        const what = act.dataset.msgAct
        if (what === 'copy' || what === 'turn-copy') {
          // 턴 복사: 이 턴(내 말 다음부터)의 답 글을 빈 줄로 이어서 — 답이 둘 이상인 턴의 마지막 답에만 단추가 있다
          const text = what === 'copy' ? it.text : it.turnText || it.text
          const was = act.innerHTML
          copyText(text).then((ok) => {
            if (!ok) return prompt('복사하세요', text)
            act.classList.add('done')
            act.innerHTML = icon('tick', '')
            setTimeout(() => { act.classList.remove('done'); act.innerHTML = was }, 1400)
          })
        } else if (what === 'fork') {
          guard(() => this.fork())
        } else {
          this.input.value = it.text
          this.autosize()
          this.input.focus()
        }
        return
      }
      const cp = ev.target.closest('.md-copy')
      if (cp) {
        const code = cp.closest('.md-code')?.querySelector('pre code')?.textContent ?? ''
        copyText(code).then((ok) => {
          if (!ok) return prompt('복사하세요', code)
          toast('코드를 복사했습니다', 'ok')
          cp.textContent = '복사됨'
          setTimeout(() => { cp.textContent = '복사' }, 1200)
        })
      }
      // 셸 코드블록 실행 — 로컬 셸이 없는 웹에선 에이전트에게 실행을 맡긴다 (앱은 직접 돌려 결과를 보낸다)
      const rn = ev.target.closest('.md-run')
      if (rn) {
        const c = rn.dataset.run || ''
        rn.textContent = '보냄'
        rn.disabled = true
        guard(() => this.send(`다음 명령을 실행하고 결과를 보여줘:\n\n${c}`))
      }
      // 답 속 파일 경로 · 변경 파일 줄 — 오른쪽 탐색기에서 연다 (⌘/Ctrl 클릭은 Finder, 처리메모 10)
      const mp = ev.target.closest('.md-path, [data-open-path]')
      if (mp) {
        ev.preventDefault()
        guard(() => this.openPath(mp.dataset.path || mp.dataset.openPath, Number(mp.dataset.line) || null, ev.metaKey || ev.ctrlKey))
        return
      }
      /* 답 속 링크 — 오른쪽 사이드바 브라우저에서 연다 (새, 2026-11-19)
       * 변경 전 정책: http(s) 링크는 target="_blank" 라 늘 새 탭에서 열렸다.
       * 변경 후 정책: 그냥 누르면 사이드바 브라우저 탭에서 띄운다. ⌘/Ctrl·Shift·Alt 클릭과 가운데 단추는 전처럼 새 탭.
       * 변경 이유: 채팅 링크를 사이드바 브라우저에서 열기 (사용자 처리메모 11, 2026-11-19). 앱과 웹을 같이 맞춘다.
       * 영향 범위: 대화 안 http(s) 링크만. 그 밖의 링크(해시·mailto 등)는 브라우저 기본 동작 그대로. */
      const la = ev.target.closest('.ws-log a[href]')
      if (la && /^https?:/i.test(la.getAttribute('href') || '') && !ev.metaKey && !ev.ctrlKey && !ev.shiftKey && !ev.altKey && !ev.button) {
        ev.preventDefault()
        this.openInBrowser(la.href)
        return
      }
      // 오류 줄 단추 — 자세히 · 복사 · 다시 시도
      const ea = ev.target.closest('[data-err-act]')
      if (ea) { this.errorAction(ea.dataset.errAct, ea); return }
      // 도구 결과 복사 (실패한 결과의 원문)
      const tc = ev.target.closest('.tg-copy')
      if (tc) {
        ev.preventDefault()
        copyText(tc._copy || '').then((ok) => ok ? toast('결과를 복사했습니다', 'ok') : prompt('복사하세요', tc._copy || ''))
        return
      }
      // 턴 과정 상자를 사람이 열거나 닫으면 그 뒤로는 저절로 접지 않는다
      const bs = ev.target.closest('.turn-work > summary')
      if (bs) bs.parentElement.dataset.touched = '1'
      // 미니맵 표시 — 그 메시지가 화면 맨 위에 딱 붙지 않게 살짝 아래에 뜨게 (접힌 과정 상자 안이면 연다)
      const mk = ev.target.closest('[data-map]')
      if (mk) {
        const it = this.items[Number(mk.dataset.map)]
        if (it?.box && !it.box.el.open) it.box.el.open = true
        this.stopFollow()
        if (it?.node) this.log.scrollTo({ top: it.node.offsetTop - 56, behavior: 'smooth' })
      }
    })
    const form = el.querySelector('.ws-input')
    form.addEventListener('submit', (ev) => {
      ev.preventDefault()
      // 끊긴 동안 ⌘↩ 로 보내도 글을 지우지 않는다
      if (!this.conn) { toast('데몬과 연결이 끊겨 있습니다 — 다시 연결되면 보내세요', 'error'); return }
      // 접어 둔 긴 붙여넣기는 토큰이 남은 것만 펼쳐 보낸다 (지운 토큰의 원문은 버린다)
      const text = expandPastes(this.input.value, this.pastes)
      this.pastes = []
      this.input.value = ''
      this.recall.reset()
      this.clearDraft()
      this.autosize()
      this.closeComplete()
      askNotify()
      guard(() => this.send(text))
    })
    this.input.addEventListener('keydown', (ev) => {
      // 자동완성 팝업이 떠 있으면 ↑↓ 고르기 · Tab·↩ 넣기 · Esc 닫기가 먼저다 (↩ 줄바꿈·보내기, ↑↓ 이전 메시지보다 앞선다)
      if (this.comp && !ev.isComposing && ev.keyCode !== 229) {
        if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') { ev.preventDefault(); this.moveComplete(ev.key === 'ArrowDown' ? 1 : -1); return }
        if ((ev.key === 'Tab' || ev.key === 'Enter') && !ev.metaKey && !ev.ctrlKey && !ev.shiftKey && !ev.altKey) { ev.preventDefault(); this.acceptComplete(); return }
        if (ev.key === 'Escape') { ev.preventDefault(); ev.stopPropagation(); this.closeComplete(); return }
      }
      /* ↩ 는 줄바꿈, ⌘↩·⌃↩ 는 보내기 (변경)
       * 변경 전 정책: ↩ 로 바로 보내고 ⇧↩ 로 줄바꿈했다 — 여러 줄을 적다가 ↩ 를 누르면 미처 못 적은 채로 전송돼 날아갔다.
       * 변경 후 정책: ↩ 는 줄바꿈(한글 조합 확정 포함 — 막지 않는다), ⌘↩·⌃↩ 나 보내기 단추로 보낸다. 입력창 안내 문구도 바꾼다.
       * 변경 이유: 웹 채팅 입력창에서 엔터를 치면 개행되지 않고 전송돼 버린다 (소유자 2026-11-12).
       * 영향 범위: 웹 입력창 키 동작만. 대기열 편집 등 다른 흐름은 그대로. */
      if (ev.key === 'Enter' && (ev.metaKey || ev.ctrlKey) && !ev.isComposing && ev.keyCode !== 229) {
        ev.preventDefault()
        if (!this.input.value.trim()) return
        form.requestSubmit()
      }
      // ↑↓ 이전 메시지 (InputRecall 주석 참고) — 조합 중·⇧⌥⌘⌃ 를 같이 누르면 가로채지 않는다
      if ((ev.key === 'ArrowUp' || ev.key === 'ArrowDown') && !ev.isComposing && ev.keyCode !== 229
        && !ev.shiftKey && !ev.altKey && !ev.metaKey && !ev.ctrlKey) {
        const t = this.input
        const up = ev.key === 'ArrowUp'
        // ↑ 는 캐럿이 첫 줄, ↓ 는 마지막 줄일 때만 (아니면 글 안에서 줄 이동)
        if (up ? t.value.slice(0, t.selectionStart).includes('\n') : t.value.slice(t.selectionEnd).includes('\n')) return
        const sent = InputRecall.entries(this.items.filter((it) => it.kind === 'user').map((it) => it.text))
        const next = up ? this.recall.older(t.value, sent) : this.recall.newer(t.value, sent)
        if (next == null) return
        ev.preventDefault()
        t.value = next
        t.selectionStart = t.selectionEnd = next.length
        this.autosize()
        t.scrollTop = t.scrollHeight
      }
    })
    this.input.addEventListener('input', () => { this.autosize(); this.saveDraft(); guard(() => this.updateComplete()) })
    // 캐럿만 옮겨도 자동완성 대상이 바뀐다 (← → Home End · 눌러서 옮김). 입력창을 떠나면 닫는다
    this.input.addEventListener('keyup', (ev) => { if (['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(ev.key)) guard(() => this.updateComplete()) })
    this.input.addEventListener('click', () => guard(() => this.updateComplete()))
    this.input.addEventListener('blur', () => this.closeComplete())
    this.el.querySelector('.ws-complete').addEventListener('mousedown', (ev) => {
      const row = ev.target.closest('[data-comp]')
      if (!row) return
      ev.preventDefault()
      this.comp.at = Number(row.dataset.comp)
      this.acceptComplete()
    })
    // 확인 카드: 키는 document 에서 먼저(capture) 받아 입력창보다 앞선다. 5번 메모 칸의 글은 그대로 따라 적는다
    document.addEventListener('keydown', (ev) => this.approvalKey(ev), true)
    // 질문 카드도 같은 규칙으로 키를 먼저 받는다 (확인 카드와 동시에 보이는 일은 없다 — 먼저 온 것만)
    document.addEventListener('keydown', (ev) => this.questionKey(ev), true)
    /* Esc 로 멈추기 (새, 2026-11-14)
     * 변경 전 정책: 응답은 멈춤 단추로만 멈췄다. Esc 는 메뉴·창 닫기와 확인 카드(4 아니요)에만 썼다.
     * 변경 후 정책: 응답 중이고 메뉴·창·확인 카드·자동완성이 없으면 Esc 로 멈춘다. 터미널·사이드바 입력칸에서 누른 Esc 는 그쪽 것이다.
     * 변경 이유: 손을 떼지 않고 멈추게 (2026-11-14). xita cli·데스크탑과 같은 키.
     * 영향 범위: xita 웹 채팅이 화면에 떠 있을 때의 Esc. */
    document.addEventListener('keydown', (ev) => {
      if (ev.key !== 'Escape' || ev.isComposing || !this.busy || !this.el.isConnected) return
      if (this.comp || this.approvals.length || this.questions.length || document.getElementById('modal') || document.getElementById('popmenu')) return
      const t = ev.target
      if (t instanceof HTMLElement && t !== document.body && !this.el.querySelector('.ws-chat').contains(t)) return
      ev.preventDefault()
      this.cancel()
    }, true)
    el.addEventListener('input', (ev) => {
      if (ev.target.matches?.('.ap-note')) this.apNote = ev.target.value
      // 질문 카드의 직접 입력 칸 글도 따라 적는다 (다시 그려도 남게)
      const q = this.frontQuestion()
      if (q && ev.target.matches?.('.q-type')) q.typing = ev.target.value
    })
    /* 긴 붙여넣기 (새, 2026-11-14)
     * 변경 전 정책: 붙여넣은 글은 길이와 상관없이 입력창에 그대로 들어갔다 (긴 로그를 붙이면 입력창이 글로 덮였다).
     * 변경 후 정책: 20줄 이상이거나 15,000자 이상이면 입력창에 `[Paste #n +N lines]` 토큰만 넣고 원문은 따로 둔다.
     *   보낼 때 토큰이 남은 것만 메시지 끝에 `<pasted #n>` 블록으로 붙인다(지운 토큰의 원문은 버린다). xita cli 와 같은 형식.
     * 변경 이유: 긴 글을 붙여도 입력창이 쓸 만하게 (2026-11-14).
     * 영향 범위: xita 웹 채팅 입력창의 글 붙여넣기. 짧은 글·그림·파일 붙여넣기는 그대로. */
    this.input.addEventListener('paste', (ev) => {
      const files = [...(ev.clipboardData?.items || [])].filter((i) => i.kind === 'file').map((i) => i.getAsFile()).filter(Boolean)
      if (files.length) { ev.preventDefault(); files.forEach((f) => guard(() => this.attach(f))); return }
      const text = (ev.clipboardData?.getData('text/plain') || '').replace(/\r\n?/g, '\n')
      const lines = lineCount(text)
      if (lines < PASTE_MIN_LINES && text.length < PASTE_MIN_CHARS) return
      ev.preventDefault()
      const n = ++this.pasteSeq
      this.pastes.push({ n, text })
      const t = this.input
      t.setRangeText(`[Paste #${n} +${lines} lines] `, t.selectionStart, t.selectionEnd, 'end')
      this.autosize()
      this.saveDraft()
    })
    // 고른 글 인용 단추 — 글을 고르면 그 옆에 뜨고, 누르면 입력창 끝에 "> " 인용으로 붙인다
    document.addEventListener('selectionchange', () => {
      if (!this.el.isConnected || this.quoteFrame) return
      this.quoteFrame = requestAnimationFrame(() => { this.quoteFrame = 0; this.updateQuote() })
    })
    // 마우스로 고르면 놓는 순간 바로 (키보드 선택은 위의 selectionchange 로)
    this.log.addEventListener('mouseup', () => this.updateQuote())
    const quote = this.el.querySelector('.ws-quote')
    quote.addEventListener('mousedown', (ev) => { ev.preventDefault(); this.useQuote() })
    const chat = el.querySelector('.ws-chat')
    chat.addEventListener('dragover', (ev) => { if ([...ev.dataTransfer.types].includes('Files')) ev.preventDefault() })
    chat.addEventListener('drop', (ev) => {
      const files = [...(ev.dataTransfer?.files || [])]
      if (files.length) { ev.preventDefault(); files.forEach((f) => guard(() => this.attach(f))) }
    })
    const file = el.querySelector('input[type="file"]')
    file.addEventListener('change', () => { [...file.files].forEach((f) => guard(() => this.attach(f))); file.value = '' })
    // 사이드바 폭 끌어서 조절
    const grip = el.querySelector('.ws-grip')
    // 끄는 동안은 폭 변수만 바꾸고(대화를 다시 배치하지 않는다), 놓을 때 한 번 배치한다
    grip.addEventListener('pointerdown', (ev) => {
      ev.preventDefault()
      grip.setPointerCapture(ev.pointerId)
      // 폭을 직접 맞춘 사이드바는 대화 칸이 좁아져도 저절로 접지 않는다 (autoSide)
      this.sideUser = true
      const body = el.querySelector('.ws-body')
      const move = (e) => {
        const r = body.getBoundingClientRect()
        this.sideWidth = Math.max(300, Math.min(900, r.right - e.clientX))
        body.style.setProperty('--side', this.sideWidth + 'px')
      }
      const up = () => { grip.removeEventListener('pointermove', move); grip.removeEventListener('pointerup', up); this.layout() }
      grip.addEventListener('pointermove', move)
      grip.addEventListener('pointerup', up)
    })
  }

  async action(name, el) {
    switch (name) {
      case 'side': this.sideOpen = !this.sideOpen; this.sideUser = this.sideOpen; this.layout(); break
      case 'new': await this.open(null); break
      case 'clip': this.el.querySelector('input[type="file"]').click(); break
      case 'stop': this.cancel(); break
      case 'sessions': this.sessionsPopover(el); break
      case 'more':
        showMenu(el, [
          { label: '대화 전체 복사', run: () => this.copyAll() },
          { label: '이름 바꾸기…', run: () => this.rename() },
          { label: '이 대화 갈라치기 (새 대화로 복사해 이어가기)', run: () => this.fork() },
        ])
        break
      // 공용 선택기 (2026-12-24) — 세션 모델 목록을 provider 별로 묶어 보인다. 고르면 전처럼 /models·/effort 를 보낸다
      case 'model':
        showMenu(el, modelMenuEntries({
          groups: groupModels(this.models),
          value: this.status.provider ? `${this.status.provider}/${this.status.model}` : this.status.model,
          run: (v) => this.command(`/models ${v}`),
        }))
        break
      case 'effort':
        showMenu(el, effortMenuEntries({ efforts: EFFORTS, value: this.status.effort || 'default', run: (e) => this.command(`/effort ${e}`) }))
        break
      case 'metrics': showPopover(el, this.metricsHtml()); break
      case 'branch': await this.branchMenu(el); break
      case 'cwd': this.cwdPopover(el); break
      // 다음 말 제안 카드 — 누르면 입력창에만 채운다(보내지 않는다). 카드는 입력창이 찬 동안 숨는다
      case 'suggest': this.input.value = this.suggestion || ''; this.autosize(); this.input.focus(); break
      case 'suggest-off': this.suggestion = null; this.renderSuggest(); break
      case 'mode':
        showMenu(el, [['auto', '묻지 않고 실행'], ['ask', '수정·명령 전에 묻기'], ['plan', '읽기만, 계획 먼저']].map(([k, l]) => ({
          label: `${k === (this.status.mode || 'auto') ? '✓ ' : ''}${k} · ${l}`, run: () => this.command(`/mode ${k}`),
        })))
        break
      case 'term-restart': await this.termRestart(); break
      case 'files-reload':
        await this.filesLoad()
        // 에디터가 떠 있으면 그 파일도 디스크에서 다시 읽게 한다 (저장 안 한 글은 에디터 확인 바가 지킨다)
        if (this.pane('files').querySelector('.ws-editor:not([hidden])')) {
          this.pane('files').querySelector('.ws-editor:not([hidden])').contentWindow?.postMessage({ type: 'reload' }, location.origin)
        } else if (this.filePath) {
          // 그림·안내 미리보기는 고른 파일이 그대로면 다시 안 읽혔다 — 함께 갱신 (처리메모 12)
          await this.previewPath(this.filePath)
        }
        break
      case 'file-open': await post('/v1/dev/open', { path: el.dataset.path }); break
      case 'file-reveal': await post('/v1/dev/open', { path: el.dataset.path, reveal: true }); break
      case 'git-reload': await this.gitLoad(); break
      case 'git-commit': await this.gitCommit(); break
      case 'jump': this.toBottom(); break
      case 'refresh': await this.refresh(); break
      case 'web-reload': { const f = this.el.querySelector('.ws-web iframe'); if (f) f.src = f.src } break
      case 'web-tab': window.open(this.el.querySelector('.ws-web iframe')?.src || 'about:blank', '_blank', 'noopener'); break
    }
  }

  /* 화면에 다시 붙을 때 (다른 메뉴에서 돌아옴) — `entered` 는 이번에 화면에 새로 붙였는가
   * 변경 전 정책: 그릴 때마다(5분마다 도는 현황 갱신 포함) 대화 맨 아래로 내렸다 — 올려 읽던 자리가 튀었다.
   * 변경 후 정책: 다른 메뉴에서 들어와 새로 붙을 때만 맨 아래(최신 응답)로 간다. 이미 떠 있는 채팅을 다시 그릴 때는 자리를 둔다.
   * 변경 이유: 5분 갱신이 읽던 위치를 바닥으로 튕기던 결함 (2026-11-14).
   * 영향 범위: xita 웹 제품 채팅·보고함 대화의 스크롤. 들어올 때 최신 응답으로 가는 규칙(2026-11-03)은 그대로. */
  shown(entered = true) {
    const p = state.portfolio?.products?.find((x) => x.id === this.id)
    this.el.querySelector('.ws-name').textContent = productName(this.id)
    this.el.querySelector('.ws-icon').innerHTML = icon(typeIconOf(p), '')
    this.layout()
    this.refreshOwner()
    this.watchOwner()
    if (!this.started) { this.started = true; guard(() => this.start()) }
    requestAnimationFrame(() => { this.autoSide(); this.fit?.(); if (entered) this.toBottom() })
  }

  layout() {
    const body = this.el.querySelector('.ws-body')
    body.classList.toggle('side-open', this.sideOpen)
    body.style.setProperty('--side', this.sideWidth + 'px')
    this.el.querySelector('[data-ws="side"]').classList.toggle('on', this.sideOpen)
    this.el.querySelectorAll('[data-side]').forEach((b) => b.classList.toggle('on', b.dataset.side === this.tab))
    this.el.querySelectorAll('.ws-pane').forEach((p) => { p.hidden = p.dataset.pane !== this.tab })
    if (this.sideOpen) this.showPane()
  }

  // ---- 대화 ----

  /* 처음 열 대화 고르기 (변경, 2026-11-16)
   * 변경 전 정책: 보고함에서 넘긴 세션이 없으면 이 폴더의 최근 대화(가장 나중에 만든 것)를, 폴더가 없으면(보고함 대화) 새 대화를 열었다.
   *   대화를 연 뒤 주소에서 세션을 빼므로 새로고침하면 보던 대화가 아니라 다른 대화나 빈 새 대화가 열렸다.
   * 변경 후 정책: 보고함에서 넘긴 세션 → 이 탭에서 보던 대화(탭 저장소 `xita.chat.sid.<제품>`) → 폴더의 최근 대화 순으로 연다.
   *   보던 대화가 지워졌으면(404) 기억을 지우고 다음 순서로 간다. 그 밖의 오류(데몬 끊김 등)는 전처럼 알린다.
   * 변경 이유: 웹에서 새로고침하면 대화 내역을 불러오지 않고 새 대화로 시작했다 (소유자 2026-11-16).
   * 영향 범위: xita 웹 제품 채팅·보고함 대화를 처음 열 때(새로고침 포함). 새 탭은 전처럼 폴더의 최근 대화(보고함은 새 대화)를 연다. */
  async start() {
    await this.refreshSessions()
    if (this.dead) return
    const want = this.wantSid
    this.wantSid = null
    let last = null
    try { last = sessionStorage.getItem(this.sidKey) } catch {}
    if (!want && last) {
      try { await this.open(last); return } catch (e) {
        if (e?.status !== 404) throw e
        try { sessionStorage.removeItem(this.sidKey) } catch {}
      }
    }
    await this.open(want || (this.root ? this.sessions[0]?.id || null : null))
  }

  /** 이 탭에서 보던 대화 — 새로고침하면 다시 연다 (start 주석) */
  get sidKey() { return `xita.chat.sid.${this.id}` }
  rememberSid() { try { if (this.sid) sessionStorage.setItem(this.sidKey, this.sid) } catch {} }

  async refreshSessions() {
    this.sessionsLoading = true
    try {
      const r = await get(`/v1/sessions${this.root ? `?dir=${enc(this.root)}` : ''}`)
      this.sessions = r.sessions || []
    } finally {
      this.sessionsLoading = false
    }
    this.renderHead()
  }

  /** `id` 가 없으면 새 대화 */
  async open(id) {
    const r = await post('/v1/sessions', { id: id || null, cwd: this.root })
    // 그사이 폴더가 바뀌어 새 화면으로 갈렸다 — 새 화면의 기억을 덮지 않는다 (mountWorkspace 주석)
    if (this.dead) return
    this.sid = r.id
    this.rememberSid()
    await this.apply(r.view, 'open')
    this.restoreDraft()
    this.watch()
  }

  /* 다른 화면이 보낸 턴 지켜보기 (새)
   * 변경 전 정책: 채팅은 자기가 보낸 턴만 실시간으로 그렸다. 같은 세션을 xita cli·xita 데스크탑에서 돌리면 대화를 다시 열 때까지 그대로였다.
   * 변경 후 정책: 대화를 열면 `/v1/sessions/{id}/events` 를 구독한다. 다른 화면의 턴이 시작되면 사용자 말과 응답을 실시간으로 그리고,
   *   응답 중 표시·멈춤·대기열을 내 턴처럼 쓴다. 끝나면 대화를 다시 읽어 맞추고 쌓인 대기열을 보낸다. 내 턴(origin 이 같음)은 거른다.
   *   끊기면 3초 뒤 다시 붙는다.
   * 변경 이유: 다른 곳에서 하는 대화가 채팅에 실시간으로 보이게 (소유자 2026-11-03).
   * 영향 범위: xita 웹 제품 채팅. 다른 화면이 없으면 전과 같다. */
  watch() {
    this.watcher?.abort()
    this.nextTurn = null // 다시 붙으면 도는 턴의 머리를 새로 받는다
    if (this.watching) { this.watching = false; this.approvals = []; this.questions = []; this.renderApproval(); this.setBusy(false) }
    const sid = this.sid
    if (!sid) return
    const ac = new AbortController()
    this.watcher = ac
    /* 연결 끊김 (변경, 2026-11-14)
     * 변경 전 정책: 지켜보기가 끊기면 화면에 아무 표시 없이 3초마다 다시 붙었다 (오류는 삼켰다).
     * 변경 후 정책: 붙지 못하면 대화 위 가운데에 "데몬 연결이 끊겼습니다 · 다시 연결하는 중…" 을 띄우고(누름은 막지 않는다)
     *   보내기를 막는다(쓰던 글은 그대로). 1·2·4…최대 30초 간격으로(첫 번은 0~1.5초 흔들어) 다시 붙고, 붙으면 표시를 지우고
     *   대화를 다시 읽는다. 스트림이 정상으로 끝나면 전처럼 3초 뒤 다시 붙는다. 토큰이 틀리면(401) 멈추고 토큰 화면으로 간다.
     * 변경 이유: 끊긴 줄 모르고 기다리지 않게 (2026-11-14).
     * 영향 범위: xita 웹 채팅의 지켜보기 연결과 보내기 단추. */
    const loop = async () => {
      let wait = 1000
      let first = true
      let again = false // 한 번 붙었다가 다시 붙는 것 — 그사이 지나간 턴이 있을 수 있어 대화를 다시 읽는다
      while (!ac.signal.aborted && this.sid === sid) {
        let ok = false
        try {
          const res = await fetch(`/v1/sessions/${enc(sid)}/events`, { headers: { Authorization: `Bearer ${token}` }, signal: ac.signal })
          if (res.status === 401) { get('/v1/status').catch(() => {}); return }
          // 대화 폴더가 없다(지워짐) — '연결 끊김' 으로 무한히 다시 붙지 않고 알린 뒤 멈춘다 (감사 W4, 2026-12-05)
          if (res.status === 404) { this.setConn(true); this.add('notice', '이 대화를 찾을 수 없습니다 · 목록에서 다른 대화를 열어 주세요'); return }
          if (res.ok) {
            ok = true
            if (again || !this.conn) { this.setConn(true); guard(() => this.reload()) }
            again = true
            guard(() => this.checkRelease())
            wait = 1000
            first = true
            await readSse(res, (name, data) => { if (this.sid === sid) this.observe(name, data) }, { idle: SSE_IDLE })
          }
        } catch {}
        if (ac.signal.aborted) return
        if (!ok) {
          this.setConn(false)
          await new Promise((r) => setTimeout(r, wait + (first ? Math.random() * 1500 : 0)))
          first = false
          wait = Math.min(wait * 2, 30000)
        } else {
          await new Promise((r) => setTimeout(r, 3000))
        }
      }
    }
    loop()
  }

  /* 새 버전 안내 (새, 2026-11-16)
   * 변경 전 정책: 데몬이 업데이트돼 다시 떠도 열려 있던 탭은 옛 화면(app.js)을 그대로 썼다. 새 기능(질문 카드 등)이 보이지 않았다.
   * 변경 후 정책: 지켜보기에 붙을 때마다 `/health` 의 release 를 이 페이지가 처음 본 값과 비교해, 바뀌었으면 대화 위에
   *   "xita 가 새 버전으로 업데이트됐습니다 · 새로고침" 띠를 띄운다. 누르면 새로고침한다(쓰던 글은 대화별 초안으로 남는다).
   * 변경 이유: 업데이트 전에 열린 탭이 질문 카드를 그리지 못해 턴이 멈춘 것처럼 보였다 (소유자 2026-11-16).
   * 영향 범위: xita 웹 채팅 위 안내 띠. 데몬 버전이 같으면 보이지 않는다. */
  async checkRelease() {
    const h = await fetch('/health').then((r) => r.json()).catch(() => null)
    const rel = h?.release || h?.version
    if (!rel) return
    bootRelease ??= rel
    const box = this.el.querySelector('.ws-stale')
    if (box) box.hidden = rel === bootRelease
  }

  /** 연결 표시 · 보내기 막기 */
  setConn(on) {
    if (this.conn === on) return
    this.conn = on
    this.el.querySelector('.ws-conn').hidden = on
    this.updateSend()
  }

  /** 다시 붙은 뒤: 응답 중이 아니면 대화를 다시 읽어 맞춘다 */
  async reload() {
    if (!this.sid) return
    // 끝을 놓친 지켜보던 턴 — 데몬에서 끝났으면 끝 처리(대기열 포함)를 한다 (endWatched 주석)
    if (this.watching && await this.idleAfterGrace() && this.watching) { this.endWatched(); return }
    if (!this.busy) {
      const r = await get(`/v1/sessions/${enc(this.sid)}/view`)
      await this.apply(r, 'sync')
      await this.drainIfIdle()
    }
    await this.refreshSessions().catch(() => {})
  }

  /** 쉬는 중인데 대기열이 남았으면 — 데몬에서도 도는 턴이 없을 때만 — 이어서 보낸다 (endWatched 주석).
   *  탭 복귀가 데몬이 내려가 있던 사이에 일어나 확인을 못 했어도, 다시 붙을 때(reload) 여기서 보낸다 */
  async drainIfIdle() {
    if (this.busy || this.watching || !this.steering.length) return
    if (await this.idleAfterGrace() && !this.busy && !this.watching) await this.afterTurn()
  }

  /** 데몬에서 이 대화에 도는 턴이 없나 — 2초 기다려 그사이 도는 턴 머리(watch/turn)가 오지 않았고 데몬도 쉬고 있을 때만 true.
   *  데몬이 막 다시 떠 살아 있는 워커에 아직 붙기 전(busy 가 잠깐 false)을 끝난 턴으로 오인하지 않게 한다 */
  async idleAfterGrace() {
    const t = performance.now()
    await new Promise((r) => setTimeout(r, 2000))
    if ((this.turnHeadAt || 0) > t) return false
    const s = await get(`/v1/sessions/${enc(this.sid)}`).catch(() => null)
    return !!s && !s.busy && (this.turnHeadAt || 0) <= t
  }

  /** 끊김 안내 줄을 지운다 — 대화를 다시 맞추면(apply) 부른다 (stream catch 주석, 2026-12-03) */
  clearDropNotice() {
    const it = this.dropNotice
    this.dropNotice = null
    if (!it) return
    it.node?.remove()
    const i = this.items.indexOf(it)
    if (i >= 0) this.items.splice(i, 1)
  }

  /* 돌아오면 다시 붙기 (새)
   * 변경 전 정책: 탭을 오래 비워 두면(폰 잠금·다른 앱) 지켜보기 스트림이 끊기거나 멈춰, 다시 들어오면 새로고침해야 대화가 맞았다.
   * 변경 후 정책: 탭이 다시 보이거나(visibilitychange·pageshow) 인터넷이 다시 붙으면(online) 화면에 떠 있는 채팅이
   *   지켜보기를 새로 붙이고, 대화·세션 목록·승인 요청을 뒤에서 다시 읽는다 (페이지 새로고침 없음). 내 턴이 도는 중이면 대화는 그대로 둔다.
   * 변경 이유: 웹을 계속 열어 두지 않는 일이 많다 (소유자 2026-11-04).
   * 영향 범위: xita 웹 제품 채팅. 다른 화면은 다음 그리기 때 읽는다. */
  async resync() {
    if (!this.started || !this.sid || !this.el.isConnected) return
    this.watch()
    if (!this.busy) {
      const r = await get(`/v1/sessions/${enc(this.sid)}/view`).catch(() => null)
      if (r) await this.apply(r, 'sync')
      // 비운 사이 턴이 끝났는데 대기열이 남았으면 이어서 보낸다 — 아직 돌면 지켜보기가 끝에 보낸다 (endWatched 주석)
      await this.drainIfIdle()
    }
    await this.refreshSessions().catch(() => {})
    this.refreshOwner()
  }

  /* 이 대화만 새로고침 (새, 2026-12-26)
   * 변경 전 정책: 표시가 어긋나면 페이지 전체를 새로고침해야 했다.
   * 변경 후 정책: 머리줄의 새로고침 단추가 이 대화의 기록을 다시 받아 그리고, 화면 연결(내 턴 스트림·지켜보기)을 새로 맺는다.
   *   도는 턴이 있으면 데몬이 시작 시각과 함께 다시 알려 주므로 작업 중 표시·질문·승인 카드가 돌아온다. 턴은 멈추지 않고,
   *   쓰던 글·붙인 파일·사이드바는 그대로 둔다. 기록을 받지 못하면 화면을 바꾸지 않는다.
   * 변경 이유: 작업 중 표시가 안 보일 때 채팅 안에서 바로 최신으로 맞추게 (소유자 2026-12-26).
   * 영향 범위: xita 웹 채팅 화면. 보낸 말이 아직 데몬에 닿는 중이면 아무것도 바꾸지 않는다. */
  async refresh() {
    if (!this.sid || this.refreshing) return
    const sid = this.sid
    const btn = this.el.querySelector('[data-ws="refresh"]')
    this.refreshing = true
    btn.disabled = true
    btn.classList.add('spinning')
    try {
      const view = await get(`/v1/sessions/${enc(sid)}/view`)
      if (this.sid !== sid || (this.busy && !this.watching && !this.ownStream)) return
      this.watcher?.abort()
      this.ownStream?.abort()
      this.ownStream = null
      this.adoptOwn = true // 도는 턴이 이 화면이 보낸 것이어도 지켜보기로 받는다
      this.nextTurn = null
      this.watching = false
      this.approvals = []
      this.questions = []
      this.setBusy(false)
      await this.apply(view, 'open')
      if (this.sid !== sid) return
      this.watch()
      await this.refreshSessions()
      this.refreshOwner()
    } finally {
      this.refreshing = false
      btn.disabled = false
      btn.classList.remove('spinning')
    }
    await this.drainIfIdle()
  }

  observe(name, data) {
    let v = {}
    try { v = JSON.parse(data) } catch {}
    // 내 턴은 내 스트림으로 그린다 — 그 스트림이 끊겨 이어 받는 중(adoptOwn)이면 지켜보기로 받는다
    if (v.origin && v.origin === this.origin && !this.adoptOwn) return
    // 이벤트를 놓쳤다 — 따라가던 턴은 끝날 때 대화를 다시 읽고, 쉬는 중이면 지금 다시 읽는다 (감사 W2, 2026-12-05)
    if (name === 'watch/lagged') { if (!this.watching && !this.busy) guard(() => this.reload()); return }
    // 데몬 대기열 상태 (2026-12-21) — 쌓인 말과 멈춤 여부를 카드로 그린다
    if (name === 'queue') { this.setQueue(v); return }
    if (name === 'watch/turn') {
      // 도는 턴 머리를 받은 시각 — 끝을 놓쳤는지 볼 때 아직 도는 턴으로 가린다 (idleAfterGrace)
      this.turnHeadAt = performance.now()
      // 다시 붙을 때 도는 턴의 시작을 또 받는다 — 서버 시작 시각 t 가 있으면 그때부터 시계를 돌린다 (newTurn 주석, 2026-11-16)
      if (this.watching) return
      /* 앞 턴 정리 중에 온 다음 턴 (변경, 2026-12-22)
       * 변경 전 정책: 내 턴 스트림이 아직 닫히지 않았으면(busy) 다음 턴 시작을 버렸다. 대기열은 데몬이 앞 턴이 끝나자마자 다음 말을
       *   돌리므로 이 순서가 흔했고, 카드는 지워졌는데 내 말과 답은 그려지지 않았다.
       * 변경 후 정책: 그 턴의 이벤트를 모아 두었다가(nextTurn) 내 스트림 정리가 끝나면 순서대로 그린다(playNext).
       * 변경 이유: 웹에서 대기열에 넣어 보낸 말이 화면에 안 보임 (사용자 2026-12-22).
       * 영향 범위: 내 턴 바로 뒤에 이어지는 다른 턴(대기열·다른 화면)의 표시. */
      if (this.busy) { this.nextTurn = [[name, data]]; return }
      this.watching = true
      this.lastReason = ''
      this.turn = newTurn(v.t)
      const shown = v.images ? `${v.input || ''}\n[그림 ${v.images}장]` : v.input || ''
      /* 이미 그린 이 턴의 사용자 말 (변경, 2026-12-19)
       * 변경 전 정책: 마지막 줄이 같은 사용자 말이 아니면 사용자 말을 붙였다.
       * 변경 후 정책: 턴 도중 열면 데몬이 그 턴의 지금까지 기록(사용자 말·답·도구)을 준다 — 이 턴 시작(t) 이후 시각의 사용자 줄이
       *   이미 있으면 붙이지 않는다. 옛 데몬(t 없음)·기록에 없을 때는 전과 같다.
       * 변경 이유: 긴 작업 도중 새로고침하면 이전 대화가 안 보이던 것을 고치면서(데몬 view_now), 사용자 말이 대화 끝에 한 번 더 붙지 않게.
       * 영향 범위: 지켜보기로 붙은 턴의 사용자 말 표시 하나. */
      const last = this.items[this.items.length - 1]
      const drawn = v.t != null && this.items.some((it) => it.kind === 'user' && it.logged && it.at >= v.t)
      if (!drawn && (last?.kind !== 'user' || last.text !== shown)) this.add('user', shown)
      this.segStart = this.turn.started // 과정 상자 머리도 턴 시작부터 — add() 의 mount 가 지금으로 덮은 것을 되돌린다
      this.setBusy(true)
      this.renderComposer()
      return
    }
    if (!this.watching) { this.nextTurn?.push([name, data]); return }
    if (name === 'steered' && !this.steering.includes(v.text)) this.add('user', v.text || '')
    this.handle(name, data)
    if (name !== 'summary' && name !== 'error') return
    this.endWatched()
  }

  /** 앞 턴을 정리하는 동안 모아 둔 다음 턴을 그린다 (observe 의 nextTurn 주석) */
  playNext() {
    const held = this.nextTurn
    this.nextTurn = null
    for (const [name, data] of held || []) this.observe(name, data)
  }

  /* 지켜보던 턴 끝 처리 (함수로 뺌, 2026-12-20)
   * 변경 전 정책: 끝 처리(응답 중 풀기·대화 다시 읽기·대기열 보내기)는 지켜보기가 summary·error 를 받을 때만 했다.
   *   폰 화면이 꺼지거나 탭을 바꾸는 사이 턴이 끝나 그 이벤트를 놓치면, 다시 붙어도(reload) 응답 중이라 건너뛰고
   *   탭 복귀(resync)는 응답 중 표시만 풀어, 쌓아 둔 대기열이 보내지지 않고 남았다.
   * 변경 후 정책: 같은 끝 처리를 endWatched 로 두고, 끊겼다 다시 붙을 때(reload) 데몬에서 턴이 이미 끝났으면 부른다.
   *   탭이 돌아올 때·다시 붙을 때 쉬는 중인데 대기열이 남았으면 이어서 보낸다(drainIfIdle). 끝 판정은 2초 유예 뒤 —
   *   그사이 도는 턴 머리(watch/turn)가 오면 아직 도는 것으로 본다(데몬이 막 다시 떠 워커에 붙기 전 오인 방지, idleAfterGrace).
   *   xita 데스크탑 ChatSession.reload 와 같은 규칙.
   * 변경 이유: 웹에서 보내 둔 대기열이 작업이 끝나도 처리되지 않고 남음 (소유자 2026-12-20).
   * 영향 범위: xita 웹 채팅의 지켜보던 턴 끝 처리. 이벤트를 받은 경우는 전과 같다. */
  endWatched() {
    this.watching = false
    this.adoptOwn = false
    this.approvals = []
    this.questions = []
    this.renderApproval()
    this.setBusy(false)
    this.renderComposer()
    guard(async () => {
      const r = await get(`/v1/sessions/${enc(this.sid)}/view`)
      // 읽는 사이 대기열의 다음 턴이 시작했으면 대화는 그대로 둔다 — 실시간으로 그리는 줄을 지우거나 겹치지 않게 (끝나면 다시 맞춘다)
      await this.apply(r, this.busy ? false : 'sync')
      // 다른 화면 턴에서 생긴 서브에이전트 하위 세션도 대화 꼭대기 목록에 반영한다
      this.renderSubsIndex()
      if (this.steering.length) { await this.afterTurn(); return }
      await this.refreshSessions()
      loadWorkspace().then(() => renderNav(route())).catch(() => {})
      this.refreshOwner()
      // 다른 화면이 보낸 턴이 끝나도 다음 말 제안을 물어 온다
      this.refreshSuggest()
    })
  }

  /* 대화 기록 맞추기 (변경, 2026-11-14)
   * 변경 전 정책: 대화를 열 때·탭이 다시 보일 때·다른 화면의 턴이 끝날 때마다 화면의 대화를 모두 지우고 기록으로 다시 그렸다
   *   (긴 대화일수록 오래 걸렸고, 실시간으로 그린 도구 결과·시간·변경 파일이 사라졌고, 읽던 자리가 맨 아래로 갔다).
   * 변경 후 정책: mode 'open'(대화를 열거나 바꿈)만 다시 그린다. 'sync' 는 화면의 내 말·답 순서가 기록의 앞부분과 같으면
   *   새로 생긴 줄만 잇고, 다르면 다시 그리되 따라가기가 꺼져 있으면 읽던 자리를 둔다. 없으면(false) 상태만 바꾼다.
   *   자동완성 후보(내장 명령 `builtin_commands` + 사용자 정의 `commands`)도 여기서 받는다.
   * 변경 이유: 큰 대화에서 버벅이지 않게, 실시간 표시를 지키게 (2026-11-14).
   * 영향 범위: xita 웹 채팅 대화 영역. 기록 내용은 그대로. */
  async apply(view, mode) {
    this.clearDropNotice()
    this.status = view.status || {}
    this.models = view.models || []
    const cmds = new Map()
    for (const c of view.builtin_commands || []) if (c?.name) cmds.set(c.name, { name: c.name, args: c.args || '', about: c.about || '' })
    for (const c of view.commands || []) if (Array.isArray(c) && c[0]) cmds.set(c[0], { name: c[0], args: '', about: c[1] || '' })
    this.cmds = [...cmds.values()]
    if (mode === 'open') {
      // 대화를 열어 바꾸면 지난 제안은 잊는다
      this.suggestion = null
      this.renderSuggest()
      await this.rebuild(view.transcript || [])
      this.toBottom()
    } else if (mode === 'sync') {
      await this.syncTranscript(view.transcript || [])
    }
    this.renderMap()
    this.renderHead()
  }

  /** 기록 줄 하나 (이어가기 transcript 의 연속된 tool 줄도 실시간처럼 묶음으로 접는다) */
  addLine(l) {
    if (l.kind === 'tool') {
      const m = l.text.match(/^← (\S+) (\S+)/)
      this.addTool({ text: l.text, name: m?.[1] || '', err: m ? m[2].toUpperCase() !== 'OK' : false }, true, l.at)
    } else {
      this.add(['user', 'assistant', 'reasoning', 'notice', 'error'].includes(l.kind) ? l.kind : 'notice', l.text, true, l.at)
    }
  }

  /* 기록 다시 그리기 (변경, 2026-11-30)
   * 변경 전 정책: 기록 줄을 한 번의 동기 루프로 그리면서 줄마다 toBottom() 이 scrollHeight 를 읽었다. 그 읽기는
   *   그때까지 쌓인 대화 전체를 다시 레이아웃하므로 줄이 늘수록 제곱으로 느려졌다(실측 2,791줄에서 메인 스레드 7.3초 멈춤).
   *   오래된 줄을 접는 CSS(.long)도 다 그린 뒤(rAF)에야 켜졌고, 그동안 화면에는 아무 표시가 없어 멈춘 것처럼 보였다.
   * 변경 후 정책: 다시 그리는 동안(bulk) 줄마다의 스크롤·미니맵·진행 줄 갱신을 멈추고 끝에 한 번만 한다.
   *   `.long` 을 그리기 전에 미리 켜고, 시작 전에 한 프레임 양보해 "대화 불러오는 중" 표시가 먼저 그려지게 한다.
   * 변경 이유: 앱·웹 채팅 내역 로딩이 느리고 멈춘 것처럼 보임 (소유자 2026-11-30).
   * 영향 범위: 그려지는 결과·순서는 같다. 따라가기가 켜져 있을 때만 끝에 맨 아래로 간다(줄마다 가지 않는다).
   *
   * (변경, 2026-12-23) 다시 그릴 때 턴 시각 줄(`.turn-meta`)도 지운다
   * 변경 전 정책: `.msg`·변경 파일·하위 세션 묶음만 지웠다. 답만 있는 턴의 시각 줄은 `.msg` 가 아닌 별도 노드라 지워지지 않아,
   *   다른 대화를 열거나 새 대화를 열어도 앞 대화의 "YYYY-MM-DD HH:mm – … · N초 작업함" 줄이 그대로 남았고
   *   다시 그릴 때마다 한 벌씩 더 쌓였다.
   * 변경 후 정책: `.turn-meta` 도 함께 지운다. 새 대화는 늘 빈 화면에서 시작한다.
   * 변경 이유: 새 대화에 지난 대화의 턴 시각 줄만 남아 있었다 (소유자 지적 2026-12-23).
   * 영향 범위: 웹 채팅의 기록 다시 그리기(대화 전환·새 대화·다시 열기). 그려지는 결과·순서는 그대로다. */
  async rebuild(lines) {
    this.box = null
    this.segStartAt = null
    this.items = []
    this.log.querySelectorAll('.msg, .ws-turn-files, .ws-subs, .turn-meta').forEach((n) => n.remove())
    // 오래된 줄은 화면에 없을 때 레이아웃을 미룬다 — 그리는 동안에도 적용되게 먼저 켠다 (drawMap 이 같은 값을 다시 맞춘다)
    this.log.classList.toggle('long', lines.length > 80)
    const loading = this.el.querySelector('.ws-loading')
    if (loading) loading.hidden = lines.length === 0
    this.bulk = true
    try {
      // 로딩 표시를 먼저 그린다 (탭이 숨어 있으면 프레임이 오지 않으므로 양보하지 않는다)
      if (lines.length && !document.hidden) await new Promise((r) => requestAnimationFrame(() => r()))
      for (const l of lines) this.addLine(l)
      if (!this.busy) this.endBox()
    } finally {
      this.bulk = false
      if (loading) loading.hidden = true
      this.renderMap()
      this.markTyping()
      this.el.querySelector('.ws-placeholder').hidden = this.items.length > 0
    }
    this.renderSubsIndex()
  }

  /* 이 대화의 서브에이전트 세션 목록 (새, 2026-11-16)
   * 변경 전 정책: 서브에이전트 자식 세션은 웹 어디에도 나오지 않아 최종 보고 안의 session id 글자만 남았다.
   * 변경 후 정책: 대화 꼭대기에 "하위 세션 N개" 를 두고, 눌러 그 자식 기록(지시·추론·도구·보고)을 자리에서 펼친다.
   *   기록(transcript) 줄에는 자식 id 가 없어 결과 줄 버튼과 별개로 이 목록에서도 연다.
   * 변경 이유: 서브에이전트가 뭘 했는지 지난 대화에서도 들여다보게 (소유자 요청 2026-11-16).
   * 영향 범위: xita 웹 채팅 꼭대기 한 줄. 하위 세션이 없는 대화에는 보이지 않는다. */
  async renderSubsIndex() {
    const old = this.log.querySelector('.ws-subs')
    const wasOpen = old?.open === true
    old?.remove()
    if (!this.sid) return
    let list
    try { list = (await api('GET', `/v1/sessions/${enc(this.sid)}/agents`)).agents || [] } catch { return }
    if (!list.length) return
    const d = document.createElement('details')
    d.className = 'ws-subs'
    d.open = wasOpen
    /* 하위 세션에 쓴 시간·토큰·비용 (새, 2026-11-19, C5)
     * 변경 전 정책: 행은 종류·상태·단계·도구 수뿐이라 어떤 자식이 비싸고 오래 걸렸는지 알 수 없었다.
     * 변경 후 정책: 데몬이 준 elapsed_ms·토큰·cost_usd 를 행 뒤에 붙이고, 머리에는 비용 합계를 보인다.
     *   값이 없으면(옛 데몬·usage 없는 옛 로그) 그 부분은 붙지 않아 지금과 똑같이 보인다.
     * 변경 이유: 서브에이전트 비용을 목록에서 바로 비교하게 (분석 C5, 소유자 지시 2026-11-19).
     * 영향 범위: 하위 세션 목록 표시만. 표기는 웹의 다른 곳과 같은 durKo·commas·usd 를 쓴다. */
    const costSum = list.reduce((s, a) => s + (Number.isFinite(a.cost_usd) ? a.cost_usd : 0), 0)
    const sumText = costSum > 0 ? ` · 총 ${usd(costSum)}` : ''
    d.innerHTML = `<summary>하위 세션 ${commas(list.length)}개${sumText} · 서브에이전트 기록</summary><div class="subs-body"></div>`
    const body = d.querySelector('.subs-body')
    for (const a of list) {
      const b = document.createElement('button')
      b.type = 'button'
      b.className = 'subs-row'
      const tok = (a.input_tokens ?? 0) + (a.output_tokens ?? 0)
      const extra = [
        a.elapsed_ms > 0 ? durKo(a.elapsed_ms) : null,
        tok > 0 ? `${commas(tok)} 토큰` : null,
        Number.isFinite(a.cost_usd) ? usd(a.cost_usd) : null,
      ].filter(Boolean).join(' · ')
      b.innerHTML = `<b>${esc(a.description || a.id)}</b> <span class="muted">${esc(a.kind)} · ${a.status === 'done' ? '마침' : a.status === 'interrupted' ? '끊김' : '진행 중'} · ${a.steps ?? 0}단계 ${a.tool_calls ?? 0}도구${extra ? ` · ${extra}` : ''}</span>`
      b.addEventListener('click', async () => {
        if (b.dataset.loaded === '1') { d.open = true; return }
        try {
          const v = await api('GET', `/v1/sessions/${enc(this.sid)}/agents/${enc(a.id)}`)
          const pre = document.createElement('pre')
          pre.className = 'subs-view'
          pre.textContent = (v.transcript || [])
            .map((t) => (t.kind === 'user' ? `지시: ${t.text}` : t.kind === 'reasoning' ? `(추론) ${t.text}` : t.text))
            .join('\n\n')
          b.after(pre)
          b.dataset.loaded = '1'
          d.open = true
        } catch (e) {
          b.title = e.message || String(e)
        }
      })
      body.appendChild(b)
    }
    this.log.prepend(d)
    // 도는 백그라운드 과제가 있으면 15초마다 목록을 다시 읽는다 (상태·단계가 바뀌게 — 백그라운드 자식은 턴이 끝나도 돈다)
    if (list.some((a) => a.status !== 'done') && !this.subsTimer) {
      const sid = this.sid
      this.subsTimer = setTimeout(() => {
        this.subsTimer = 0
        if (this.el.isConnected && this.sid === sid) this.renderSubsIndex()
      }, 15000)
    }
  }

  async syncTranscript(lines) {
    const norm = (s) => String(s ?? '').replace(/\n\[그림 \d+장\]$/, '').trim()
    const mine = this.items.filter((it) => it.kind === 'user' || it.kind === 'assistant')
    let k = 0
    let at = 0
    for (let i = 0; i < lines.length && k < mine.length; i++) {
      const l = lines[i]
      if (l.kind !== 'user' && l.kind !== 'assistant') continue
      if (l.kind !== mine[k].kind || norm(l.text) !== norm(mine[k].text)) { k = -1; break }
      k++
      at = i + 1
    }
    if (k === mine.length) {
      // 화면은 기록의 앞부분 — 새 말·답이 있으면 그 줄부터 잇는다 (새 내 말 앞의 남은 도구 줄은 이미 그린 것)
      const j = lines.findIndex((l, i) => i >= at && (l.kind === 'user' || l.kind === 'assistant'))
      if (j < 0) return
      const keep = this.follow
      for (const l of lines.slice(lines[j].kind === 'user' ? j : at)) this.addLine(l)
      if (!this.busy) this.endBox()
      if (keep) this.followDown()
      return
    }
    const top = this.follow ? null : this.log.scrollTop
    await this.rebuild(lines)
    if (top == null) this.toBottom()
    else this.log.scrollTop = top
  }

  renderHead() {
    const cur = this.sessions.find((s) => s.id === this.sid)
    const title = this.sid ? cur?.title || '새 대화' : '대화'
    // 긴 제목은 잘라 머리줄을 밀지 않게 (전체는 툴팁)
    const t = this.el.querySelector('.ws-title')
    t.textContent = `${clip(title, 32)} ▾`
    t.title = title
    const s = this.status
    this.el.querySelector('[data-ws="model"]').innerHTML = `${icon('cpu', '')}<span>${esc(s.model || '모델 없음')}</span> ▾`
    // 추론 강도는 뇌 아이콘 + 값만 ('effort' 글자 없이)
    const eff = this.el.querySelector('[data-ws="effort"]')
    eff.innerHTML = `${icon('brain', '')}<span>${esc(s.effort || 'default')}</span> ▾`
    eff.title = `추론 강도: ${s.effort || 'default'} (/effort)`
    eff.style.color = s.effort && s.effort !== 'default' ? EFFORT_COLOR[s.effort] || 'var(--accent)' : ''
    // 권한 모드는 입력창 아래 모델 왼쪽. auto 가 아니면 색으로 (plan 보라 · ask 주황)
    const mode = this.el.querySelector('[data-ws="mode"]')
    mode.innerHTML = `${icon('check', '')}<span>${esc(s.mode || 'auto')}</span> ▾`
    mode.style.color = s.mode === 'plan' ? 'var(--purple)' : s.mode && s.mode !== 'auto' ? 'var(--orange)' : ''
    const pct = s.ctx_window ? Math.floor((s.ctx_used * 100) / s.ctx_window) : null
    // 모델·모드·브랜치는 입력창 안 아래칸에, 상태 줄에는 메트릭 링과 경로만 (데스크톱 앱과 같은 배치, 소유자 2026-11-12)
    this.el.querySelector('.ws-status').innerHTML = `
      <button type="button" class="btn ghost sm ws-metrics" data-ws="metrics" title="${pct != null ? `컨텍스트 ${pct}% · ` : ''}메트릭 (시간 · TTFT · TPS · 토큰 · 캐시)" aria-label="메트릭">${ctxRing(pct)}</button>
      <span class="spacer"></span>${s.cwd ? `<button type="button" class="muted ellipsis ws-cwd" data-ws="cwd" title="전체 경로 보기"><bdi>${esc(s.cwd)}</bdi></button>` : ''}`
    this.el.querySelector('.ws-input-branch').innerHTML = s.branch
      ? `<button type="button" class="ws-branch" data-ws="branch" title="git 브랜치 (눌러서 바꾸기)">${icon('branch', '')}<span>${esc(s.branch)}</span></button>`
      : ''
    this.renderComposer()
    this.el.querySelector('.ws-placeholder').hidden = this.items.length > 0
    this.renderApproval()
    this.renderDeskBar()
  }

  /* 채팅 위 제안 막대 (새)
   * 변경 전 정책: 보고함 제안을 AI 와 논의하다가 처리하려면 보고함으로 돌아가 카드를 찾아야 했다.
   * 변경 후 정책: 지금 대화가 보고함 제안의 대화면(카드의 session·보고 session 이 이 대화, 또는 대화 제목이 '제안 논의: '·'제안 처리: '
   *   로 시작하고 같은 제목의 카드가 있으면) 머리줄 아래에 '제안: 제목' 막대를 띄운다. 막대에서 즉시 처리·할 일로·삭제(이유 메뉴)·
   *   보고함으로를 바로 한다 — 대화하다가 그대로 처리로 넘어가는 길. 보고함을 아직 안 읽었으면 한 번 읽는다.
   * 변경 이유: 제안을 물어보면서 바로 결정까지 (소유자 2026-11-13).
   * 영향 범위: xita 웹 채팅 머리줄 아래 한 줄. 제안 대화가 아니면 보이지 않는다. */
  renderDeskBar() {
    const bar = this.el.querySelector('.ws-desk')
    if (!bar) return
    const title = this.sessions.find((s) => s.id === this.sid)?.title || ''
    const named = title.match(/^제안 (논의|처리): (.+)$/)?.[2]?.trim()
    if (!state.desk && named && !this.deskLoading) {
      this.deskLoading = true
      loadDesk().then(() => { renderNav(route()); this.renderDeskBar() }).catch(() => {}).finally(() => { this.deskLoading = false })
    }
    let c = null
    if (this.sid) {
      for (const [, list] of deskLists()) {
        c = list.find((x) => x.type === 'advice' && (x.session === this.sid || x.report?.session === this.sid)
          || (named && x.type === 'advice' && x.title === named)) || null
        if (c) break
      }
    }
    bar.hidden = !c
    bar.innerHTML = c ? deskBarHtml(c) : ''
  }

  /** 응답 중이면 보내기는 대기열(queue)에 넣는다. 멈춤은 아이콘 단추, 대기열은 입력창 위에 쌓아 보인다 */
  renderComposer() {
    const send = this.el.querySelector('[data-role="send"]')
    send.title = this.busy ? '응답이 끝나면 보냅니다 (대기열 · ⌘↩)' : '보내기 (⌘↩)'
    this.el.querySelector('[data-ws="stop"]').hidden = !this.busy
    this.input.placeholder = this.busy ? '응답이 끝나면 보냅니다 · 대기열에서 번개 단추로 지금 반영 · Esc 멈춤' : '메시지 · / 명령 · @경로'
    this.renderSuggest()
    const q = this.el.querySelector('.ws-queue')
    q.hidden = !this.queued.length
    // 멈춘 대기열 (2026-12-21) — 앞 턴이 취소·오류로 끝나 데몬이 멈춰 둔 상태: 계속·비우기
    const heldBar = this.queueHeld
      ? `<div class="ws-q ws-q-held"><span class="ws-q-text">대기열이 멈춰 있습니다 <span class="small muted">· 앞 작업이 취소·오류·재시작으로 끝났습니다</span></span>
        <button type="button" class="btn sm primary" data-q="continue">계속</button>
        <button type="button" class="btn sm ghost" data-q="clear">비우기</button></div>`
      : ''
    q.innerHTML = heldBar + this.queued.map((m) => {
      const extra = [m.images.length ? `그림 ${m.images.length}` : '', m.files?.length ? `파일 ${m.files.length}` : ''].filter(Boolean).join(' · ')
      const canSteer = this.busy && !m.images.length && !m.files?.length && !this.queueHeld
      return `<div class="ws-q">
        <span class="ws-q-text ellipsis" title="${esc(m.input)}">${esc(m.input)}</span>${extra ? `<span class="small muted">${esc(extra)}</span>` : ''}
        <button type="button" class="icon-btn sm" data-q="steer" data-id="${m.id}" title="${canSteer ? '지금 반영 (지금 응답의 다음 단계에 끼워 넣기)' : '그림·파일이 붙은 말은 응답이 끝난 뒤 보냅니다'}" ${canSteer ? '' : 'disabled'}>${icon('bolt', '')}</button>
        <button type="button" class="icon-btn sm" data-q="edit" data-id="${m.id}" title="고치기 (입력창으로)">${icon('pencil', '')}</button>
        <button type="button" class="icon-btn sm" data-q="drop" data-id="${m.id}" title="대기열에서 빼기">${icon('x', '')}</button>
      </div>`
    }).join('')
  }

  /** 데몬 대기열 상태(`queue` 이벤트·`GET /v1/sessions/{id}`)를 거울에 넣는다. 멈춤으로 바뀌면 알린다 */
  setQueue(v) {
    const held = !!v?.held
    this.queued = (v?.queue || []).map((m) => ({ id: m.id, input: m.input, images: Array.from({ length: m.images || 0 }, () => ({})), files: [], shown: false, server: true }))
    if (held && !this.queueHeld) this.add('notice', '앞 작업이 멈춰서(취소·오류·재시작) 남은 대기열이 멈춰 있습니다 · 대기열의 \'계속\'을 누르면 이어서 보냅니다')
    this.queueHeld = held
    this.queueSeen = (this.queueSeen || 0) + 1
    this.renderComposer()
  }

  /** 대기열 카드 하나 조작: steer(지금 반영) · edit(입력창으로 되돌려 고치기) · drop(빼기) · continue(멈춤 풀기) · clear(모두 비우기) */
  async queueAction(what, id) {
    const qpath = `/v1/sessions/${enc(this.sid)}/queue`
    if (what === 'continue') { await post(qpath, { action: 'continue' }); return }
    if (what === 'clear') { await post(qpath, { action: 'clear' }); return }
    const m = this.queued.find((x) => x.id === id)
    if (!m) return
    if (what === 'steer') {
      if (!this.busy) return
      // 데몬 대기열에서 먼저 빼고 지금 턴에 끼워 넣는다 — 끼우지 못하면(턴이 막 끝남) 다시 대기열에 넣는다
      await post(qpath, { action: 'remove', id })
      try {
        await post(`/v1/sessions/${enc(this.sid)}/steer`, { text: m.input })
      } catch (e) {
        this.enqueue(m.input)
        throw e
      }
      this.suggestion = null
      this.steering.push(m.input)
      this.add('user', m.input)
      this.toBottom()
      return
    }
    // 빼기·고치기: 데몬 대기열에서 지운다 (고치기는 입력창에 되돌린다 — 그림은 되돌리지 못하고 개수만 표시했었다)
    const r = await post(qpath, { action: 'remove', id })
    this.queued = this.queued.filter((x) => x.id !== id)
    if (what === 'edit') {
      this.input.value = [m.input === '(image)' ? '' : m.input, this.input.value].filter(Boolean).join('\n')
      if (m.images.length) this.add('notice', `그림 ${m.images.length}장은 대기열에서 빠졌습니다 — 다시 붙여 주세요`)
      this.autosize()
      this.renderAttach()
      this.input.focus()
    }
    this.setQueue(r)
  }

  /** 지금 바닥(48px 안)인가 — 사람이 스크롤했을 때만 따라가기를 정하는 데 쓴다 */
  atBottom() { return this.log.scrollHeight - this.log.scrollTop - this.log.clientHeight <= 48 }
  /** 새 글이 오면 내려갈지 — 따라가기 상태 (생성자 주석) */
  near() { return this.follow }
  /* 새 글이 와서 내려갈 때 (새, 2026-12-20)
   * 변경 전 정책: 따라가기가 켜져 있으면 새 글마다 toBottom 으로 내렸다. 사람이 막 올린 스크롤의 scroll 이벤트가 오기 전에
   *   다음 글이 오면 올린 자리가 먼저 덮여, 작업 중엔 위로 올려 읽을 수 없었다.
   * 변경 후 정책: 사람 입력 뒤 400ms 안이고 바닥이 아니면 내리지 않고 따라가기를 끈다(↓ 단추가 보인다). 아니면 전처럼 내린다.
   *   보내기·↓ 단추·대화 열기 같은 명시적 이동은 toBottom 을 그대로 쓴다.
   * 변경 이유: 작업 중 스크롤이 맨 아래에 고정돼 위 내역을 볼 수 없음 (소유자 2026-12-20).
   * 영향 범위: xita 웹 채팅에서 새 글·도구 줄·과정 상자가 붙을 때의 자동 이동.
   * 2026-12-20 보강: 손가락이 닿아 있거나(touching) 사람 입력 뒤 400ms 안이면 바닥 근처여도 내리지 않는다 — 폰에서 끌어 올리기
   *   시작한 직후(아직 바닥 48px 안)에 다음 글이 와 바닥으로 되돌리면 손가락 스크롤이 끊겨 몇 번씩 다시 밀어야 했다. */
  followDown() {
    if (!this.follow) return
    if (this.touching || performance.now() - this.userScrollAt < 400) {
      if (!this.atBottom()) this.stopFollow()
      return
    }
    this.toBottom()
  }

  /* 읽는 중 (새, 2026-12-20)
   * 변경 전 정책: 대화 칸은 늘 보던 자리 고정(overflow-anchor)을 껐다(맨 아래 이동과 간섭하지 않게). 긴 대화(80줄 넘음)에서 위로
   *   올라가면 어림 높이(120px)로 두었던 지난 줄이 실제 높이로 그려지며 아래 내용이 밀려, 올리는 중에 아래로 끌려가는 느낌이었다.
   * 변경 후 정책: 따라가기를 끄면(.reading) 보던 자리 고정을 켜 그 밀림을 브라우저가 보정하게 한다. 맨 아래로 가면 다시 끈다.
   * 변경 이유: 위로 올리려 해도 계속 밑으로 스크롤되려는 것처럼 막힘 (소유자 2026-12-20).
   * 영향 범위: xita 웹 채팅 대화 칸의 스크롤 고정 CSS 하나. 보던 자리 고정을 지원하지 않는 브라우저(Safari)는 전과 같다. */
  stopFollow() {
    this.follow = false
    this.log.classList.add('reading')
    if (this.jump) this.jump.hidden = false
  }

  /** 맨 아래로 가고 따라가기를 켠다 */
  /* 맨 아래 이동 강화 (변경, 2026-12-03 / 2026-12-04 보강)
   * 변경 전 정책: scrollTop=scrollHeight 를 한 번만 썼다. 뒤늦게 높이가 바뀌면(그림·iframe 로드, content-visibility 렌더,
   *   머리 줄 접힘) 바닥에서 처진 채 다시 맞추지 않았고, 프로그램적 스크롤이 scroll 리스너에서 따라가기를 꺼뜨리기도 했다.
   * 변경 후 정책: 마지막 요소를 scrollIntoView 로 실제 화면 끝에 보낸 뒤 scrollTop 최대치로 맞춘다(content-visibility 의
   *   scrollHeight 추정치 오차 보정). 몇 프레임(5)에 걸쳐 다시 맞추고, 우리가 낸 스크롤은 autoScrollAt 으로 표시해
   *   리스너가 사람 스크롤로 오해하지 않게 한다. CSS overflow-anchor:none 으로 앵커링 간섭도 없앴다.
   * 변경 이유: 채팅 전송 후 작업중이 떠도 스크롤이 맨 아래로 안 내려감 (소유자 2026-12-03, 반복 제보). 긴 대화에서 간헐적 처짐 보강.
   * 영향 범위: xita 웹 채팅의 맨 아래 이동만. 사람이 올려 읽는 동작(따라가기 끄기)은 그대로다. */
  /* 대화 칸만 내린다 (변경, 2026-12-20)
   * 변경 전 정책: 마지막 요소에 scrollIntoView 를 쓴 뒤 scrollTop 을 최대로 맞췄다. scrollIntoView 는 대화 칸뿐 아니라 위의 모든
   *   스크롤 가능한 상자와 페이지(키보드가 뜬 폰의 화면 위치)까지 움직여, 작업 중 새 글이 올 때마다 브라우저가 입력창이 보이게
   *   올려 둔 자리를 되돌렸다 — 소프트 키보드가 입력창 아래를 덮었다.
   * 변경 후 정책: 대화 칸의 scrollTop 만 최대로 맞춘다. 늦게 바뀌는 높이(content-visibility 렌더·그림)는 전처럼 5프레임 다시 맞춘다.
   *   읽는 중 표시(.reading, 보던 자리 고정)는 푼다.
   * 변경 이유: 폰 웹에서 작업 중 갑자기 키보드가 입력창 하단을 덮음 (소유자 2026-12-20).
   * 영향 범위: xita 웹 채팅의 맨 아래 이동이 대화 칸 밖(페이지·다른 상자)을 움직이지 않는다. 대화 칸 안 결과는 같다. */
  toBottom() {
    this.follow = true
    this.autoScrollAt = performance.now()
    const started = this.autoScrollAt
    const down = () => { this.log.scrollTop = this.log.scrollHeight }
    down()
    this.log.classList.remove('reading')
    if (this.jump) this.jump.hidden = true
    if (this.bottomFrame) cancelAnimationFrame(this.bottomFrame)
    let n = 0
    const again = () => {
      this.bottomFrame = 0
      // 내리기 시작한 뒤 사람이 스크롤했으면 다시 내리지 않는다 (followDown 주석)
      if (!this.follow || this.userScrollAt > started) return
      this.autoScrollAt = performance.now()
      down()
      if (++n < 5) this.bottomFrame = requestAnimationFrame(again)
    }
    this.bottomFrame = requestAnimationFrame(again)
  }

  node(it) {
    if (it.kind === 'reasoning') {
      const d = document.createElement('details')
      d.className = 'msg reasoning'
      d.innerHTML = '<summary></summary><div class="body"></div>'
      return d
    }
    /* 도구 묶음 (이식): "생각" 과 같은 접힌 형태. summary 는 "도구 N개 · M개 실패", 몸통은 옅은 줄들 */
    if (it.kind === 'toolGroup') {
      const d = document.createElement('details')
      d.className = 'msg tool-group'
      d.innerHTML = '<summary></summary><div class="tg-body"></div>'
      return d
    }
    /* 내 말·답 (변경, 2026-11-13) — 본문(.msg-body) 아래 줄 단추(복사 · 내 말은 다시 쓰기). 앱 ChatRow 와 같은 규칙:
     * 마우스를 올리면 보이고 마지막 답은 늘 보인다(응답 중엔 숨김, CSS). 다시 쓰기는 입력창에 채우기만 한다(보내지 않는다). */
    /* 답 줄 단추 (변경, 2026-11-14)
     * 변경 전 정책: 답에는 복사 하나만 있었다.
     * 변경 후 정책: 복사 · 턴 복사(답이 둘 이상인 턴의 마지막 답에만, 그 턴의 답을 모두) · 갈라치기(마지막 답에만, `/fork`) · 작성 시각.
     * 변경 이유: 턴 단위로 가져가고 다른 방향을 따로 해 보게 (2026-11-14). xita 데스크탑과 같다.
     * 영향 범위: xita 웹 채팅 답 아래 단추. */
    if (it.kind === 'user' || it.kind === 'assistant') {
      const d = document.createElement('div')
      d.className = `msg ${it.kind}`
      const edit = it.kind === 'user'
        ? `<button type="button" class="msg-act" data-msg-act="edit" title="다시 쓰기 — 입력창에 채운다 (보내지 않는다)" aria-label="다시 쓰기">${icon('pencil', '')}</button>`
        : ''
      const more = it.kind === 'assistant'
        ? `<button type="button" class="msg-act" data-msg-act="turn-copy" title="턴 복사 — 이 턴의 답을 모두" aria-label="턴 복사" hidden>${icon('doc', '')}</button><button type="button" class="msg-act msg-fork" data-msg-act="fork" title="이 대화 갈라치기 — 새 대화로 복사해 거기서 이어가기" aria-label="갈라치기">${icon('branch', '')}</button>`
        : ''
      const at = it.at ? `<span class="msg-time">${whenText(it.at)}</span>` : ''
      d.innerHTML = `<div class="msg-body"></div><div class="msg-actions"><button type="button" class="msg-act" data-msg-act="copy" title="복사" aria-label="복사">${icon('copy', '')}</button>${edit}${more}${at}</div>`
      return d
    }
    /* 오류 줄 (변경, 2026-11-14)
     * 변경 전 정책: 오류는 빨간 판에 글 전체를 그대로 보였고, 다시 시도하려면 내 말을 다시 써야 했다.
     * 변경 후 정책: 첫 줄(240자까지)만 보이고 자세히(전체 글 창) · 복사 · 다시 시도(바로 앞 내 말을 첨부 없이 다시 보냄) 단추를 둔다.
     * 변경 이유: 긴 오류가 대화를 덮지 않고 바로 다시 해 보게 (2026-11-14).
     * 영향 범위: xita 웹 채팅 오류 줄. 오류 글은 그대로 남는다. */
    if (it.kind === 'error') {
      const d = document.createElement('div')
      d.className = 'msg error'
      d.innerHTML = '<div class="msg-body"></div><div class="err-acts"><button type="button" class="btn ghost sm" data-err-act="more" hidden>자세히</button><button type="button" class="btn ghost sm" data-err-act="copy">복사</button><button type="button" class="btn ghost sm" data-err-act="retry">다시 시도</button></div>'
      return d
    }
    return Object.assign(document.createElement('div'), { className: `msg ${it.kind}` })
  }

  paint(it) {
    if (it.kind === 'reasoning') {
      it.node.querySelector('.body').textContent = it.text
      it.node.querySelector('summary').textContent = reasoningHead(it)
    } else if (it.kind === 'toolGroup') this.paintTools(it)
    else if (it.kind === 'assistant') {
      // 응답 중인 마지막 답은 끝난 블록을 두고 마지막 블록만 다시 그린다(미리보기는 응답이 끝난 뒤 — iframe 이 깜빡이지 않게)
      const live = this.busy && it === this.items[this.items.length - 1]
      if (live) this.paintLive(it)
      else { it.md = null; it.node.querySelector('.msg-body').innerHTML = renderMd(it.text) }
    } else if (it.kind === 'user') {
      const body = it.node.querySelector('.msg-body')
      if (it.text.includes('<pasted #')) body.innerHTML = pastedHtml(it.text)
      else body.textContent = it.text
    } else if (it.kind === 'error') {
      const s = String(it.text || '')
      const first = s.split('\n')[0]
      const long = s.includes('\n') || [...first].length > 240
      it.node.querySelector('.msg-body').textContent = long ? clip(first, 240) : s
      it.node.querySelector('[data-err-act="more"]').hidden = !long
    } else (it.node.querySelector('.msg-body') ?? it.node).textContent = it.text
  }

  /* 응답 중인 답 그리기 (새, 2026-11-14)
   * 변경 전 정책: 프레임마다 지금까지 온 답 전체를 renderMd 로 다시 그려 통째로 바꿨다 (답이 길수록 느려졌다).
   * 변경 후 정책: 끝이 정해진 블록(mdBlocks 주석)은 .md-stable 에 한 번만 붙이고, 그 뒤(.md-tail)만 프레임마다 다시 그린다.
   *   새로 온 글자는 revealRanges 로 나타나게 한다. 글이 처음부터 다르면 새로 그린다. 응답이 끝나면 paint 가 한 번 다 그린다.
   * 변경 이유: 긴 답 스트리밍 CPU (2026-11-14), chatview-100-cpu 와 같은 계열.
   * 영향 범위: xita 웹 채팅에서 응답 중인 마지막 답. 그려지는 결과는 전체 렌더와 같다. */
  paintLive(it) {
    const body = it.node.querySelector('.msg-body')
    let md = it.md
    if (!md || !it.text.startsWith(md.text)) {
      body.innerHTML = '<div class="md-stable"></div><div class="md-tail"></div>'
      md = it.md = { text: '', from: 0, stable: body.firstChild, tail: body.lastChild, tailAt: -1, tailLen: 0, reveals: [] }
    }
    md.text = it.text
    const lines = it.text.replace(/\r\n?/g, '\n').split('\n')
    const blocks = mdBlocks(lines, md.from, { preview: false })
    // 다음 블록의 시작 줄과 그다음 줄까지 다 온(줄바꿈이 뒤에 온) 블록만 굳힌다 — 쓰는 중인 마지막 줄은 앞 블록의 끝을 바꿀 수 있다
    //   (`- 하나\n-` 의 `-` 가 `- 둘` 이 되면 같은 목록이다. 문단 끝은 다음 줄이 표 구분선인지도 본다)
    const last = lines.length - 1
    let keep = 0
    while (keep < blocks.length - 1 && blocks[keep + 1].start + 1 < last) keep++
    if (keep > 0) {
      md.stable.insertAdjacentHTML('beforeend', blocks.slice(0, keep).map((b) => b.html).join(''))
      md.from = blocks[keep].start
    }
    md.tail.innerHTML = blocks.slice(keep).map((b) => b.html).join('')
    if (md.tailAt !== md.from) { md.tailAt = md.from; md.tailLen = 0; md.reveals = [] }
    const len = revealText(md.tail).reduce((n, t) => n + t.data.length, 0)
    const now = performance.now()
    if (!reduceMotion()) {
      if (len > md.tailLen && len - md.tailLen <= REVEAL_MAX) md.reveals.push({ from: md.tailLen, to: len, t: now })
      md.reveals = md.reveals.filter((r) => now - r.t < REVEAL_MS && r.from < len)
      revealRanges(md.tail, md.reveals, now)
    }
    md.tailLen = len
  }

  /** 응답 중에 그리던 답이 마지막이 아니게 되면(뒤에 도구·추론이 옴) 한 번 다 그린다 (미리보기 포함) */
  finishText() {
    const last = this.items[this.items.length - 1]
    if (last?.kind === 'assistant' && last.md) { last.md = null; last.node.querySelector('.msg-body').innerHTML = renderMd(last.text) }
  }

  /* 도구 묶음 그리기 (변경, 2026-11-14)
   * 변경 전 정책: 줄이 붙을 때마다 묶음 안의 줄을 모두 지우고 다시 만들었다. 결과는 모든 도구가 같은 미리보기(앞 40줄)였다.
   * 변경 후 정책: 머리(공통 규칙 toolGroupHeader, 도는 중이면 지금 호출 한 줄)만 다시 쓰고 새 줄만 붙인다. 결과는 도구별로 —
   *   shell 은 끝이 보이는 5줄 상자(위로 스크롤해 앞을 본다), edit_file·write_file 은 경로·+추가 −삭제 칩과 색칠한 diff,
   *   실패는 '실패' 표시와 원문 복사, 그 밖은 앞 40줄. todo_write 결과가 오면 한 번 펼친다(CLI 와 같다).
   * 변경 이유: 무엇을 했는지 머리만 보고 알고, 결과를 도구에 맞게 보게 (2026-11-14).
   * 영향 범위: xita 웹 채팅 도구 묶음. */
  paintTools(it) {
    const g = it.node
    const on = this.busy && it === this.items[this.items.length - 1]
    const sum = g.querySelector('summary')
    sum.textContent = toolGroupHeader(it.lines, on)
    const cur = it.lines[it.lines.length - 1]
    if (on && cur?.text.startsWith('→ ')) sum.append(Object.assign(document.createElement('span'), { className: 'tg-now', textContent: clip(cur.text.slice(2), 60) }))
    const body = g.querySelector('.tg-body')
    for (let i = it.drawn || 0; i < it.lines.length; i++) body.appendChild(this.toolLine(it.lines[i]))
    it.drawn = it.lines.length
    if (!it.opened && it.lines.some((l) => l.text.startsWith('← todo_write') || l.name === 'subagent')) { g.open = true; it.opened = true }
  }

  toolLine(l) {
    if (l.out == null) {
      const div = document.createElement('div')
      div.className = `tg-line${l.err ? ' err' : ''}`
      div.textContent = l.text
      l.node = div
      return div
    }
    const d = document.createElement('details')
    d.className = `tg-line has-detail${l.err ? ' err' : ''}`
    l.node = d
    const s = document.createElement('summary')
    s.textContent = l.text
    const pre = document.createElement('pre')
    // 서브에이전트 결과 — 그 자식 세션 기록을 자리에서 펼쳐 본다
    if (l.sub) {
      const b = Object.assign(document.createElement('button'), { type: 'button', className: 'tg-copy', textContent: '하위 세션', title: '서브에이전트 기록 보기' })
      b.addEventListener('click', async (ev) => {
        ev.preventDefault()
        ev.stopPropagation()
        if (d.dataset.loaded === '1') { d.open = !d.open; return }
        b.textContent = '불러오는 중…'
        try {
          const v = await api('GET', `/v1/sessions/${enc(this.sid)}/agents/${enc(l.sub)}`)
          pre.textContent = (v.transcript || [])
            .map((t) => (t.kind === 'user' ? `지시: ${t.text}` : t.kind === 'reasoning' ? `(추론) ${t.text}` : t.text))
            .join('\n\n')
          d.dataset.loaded = '1'
          d.open = true
        } catch (e) {
          pre.textContent = `하위 세션을 불러오지 못했습니다: ${e.message || e}`
          d.open = true
        }
        b.textContent = '하위 세션'
      })
      s.append(b)
    }
    if (l.err) {
      s.append(Object.assign(document.createElement('span'), { className: 'tg-fail', textContent: '실패' }))
      const b = Object.assign(document.createElement('button'), { type: 'button', className: 'tg-copy', textContent: '복사', title: '결과 원문 복사' })
      b._copy = l.out
      s.append(b)
      pre.textContent = l.out
    } else if (l.change) {
      s.textContent = `← ${l.name} `
      const chip = document.createElement('span')
      chip.className = 'tg-chip'
      chip.innerHTML = `${esc(this.relPath(l.change.path))} <b class="add">+${commas(l.change.add)}</b> <b class="del">−${commas(l.change.del)}</b>`
      s.append(chip)
      pre.className = 'tg-diff'
      pre.innerHTML = l.out.split('\n').slice(1).map((x) => {
        const c = /^(\+\+\+|---)/.test(x) ? '' : x.startsWith('+') ? 'add' : x.startsWith('-') ? 'del' : x.startsWith('@@') ? 'hunk' : ''
        return c ? `<span class="${c}">${esc(x)}</span>` : esc(x)
      }).join('\n')
    } else if (l.name === 'shell') {
      // 끝 5줄이 바로 보이는 상자 — 묶음을 열면 곧 보이게 이 줄은 펼쳐 둔다
      d.open = true
      pre.className = 'tg-shell'
      pre.append(Object.assign(document.createElement('span'), { textContent: l.out }))
    } else {
      pre.textContent = l.out
    }
    d.append(s, pre)
    return d
  }

  /** 작업 폴더 안 경로는 상대로 */
  relPath(p) {
    const base = (this.status.cwd || this.root || '').replace(/\/$/, '')
    return base && p.startsWith(`${base}/`) ? p.slice(base.length + 1) : p
  }

  /** 줄 하나를 넣는다. `past` 는 기록(transcript)에서 다시 그리는 줄. `at` 은 로그 시각(epoch ms) — 없으면 라이브만 지금 시각 */
  add(kind, text, past = false, at = null) {
    const stick = this.follow
    const it = { kind, text }
    // 로그 시각을 받은 줄은 기록에서 온 줄이다 (watch/turn 사용자 말 중복 판정이 서버 시각끼리 비교하게)
    if (at != null) { it.at = at; it.logged = true }
    else if (!past && (kind === 'user' || kind === 'assistant')) it.at = Date.now()
    if (!past && kind === 'reasoning') { it.live = true; it.t0 = performance.now(); this.thinking = it }
    if (!past && kind === 'error' && this.busy) this.turnErr = true
    this.finishText()
    it.node = this.node(it)
    this.paint(it)
    this.mount(it, past)
    this.items.push(it)
    // 다시 그리는 동안(bulk)에는 줄마다 갱신하지 않는다 — 끝에 한 번(rebuild)
    if (!this.bulk) {
      this.renderMap()
      this.markTyping()
      this.el.querySelector('.ws-placeholder').hidden = true
      if (stick) this.followDown()
    }
    return it
  }

  /* 턴 과정 상자 (새, 2026-11-14)
   * 변경 전 정책: 추론·도구 묶음·중간 답·안내가 대화에 하나씩 쌓여, 긴 턴은 과정이 마지막 답을 밀어냈다.
   * 변경 후 정책: 한 구간(내 말 다음부터 다음 내 말 전까지)의 추론·도구·답·안내를 머리 하나 아래 모은다. 머리는 응답 중
   *   "작업 중 · {시간}", 끝나면 "{시간} 작업함", 기록에서 그리면 "작업 과정". 응답 중에는 펼쳐 두고, 구간이 답으로 끝나면
   *   그 마지막 답을 상자 밖으로 꺼내고 상자를 접는다(사람이 직접 열거나 닫은 상자는 두고, 오류로 끝나면 접지 않는다).
   *   오류 줄은 상자 밖에 두고, 응답 밖의 안내 줄도 상자 밖이다. 과정이 없으면 상자를 두지 않는다.
   *   실시간 턴은 상자 아래(마지막 답 다음)에 그 구간의 변경 파일을 "파일 N개 변경 · +A −D" 로 접어 둔다.
   * 변경 이유: 결과가 먼저 보이게 (2026-11-14). xita 데스크탑과 같은 규칙.
   * 영향 범위: xita 웹 채팅 대화 영역 배치. 대화 내용·기록은 그대로. */
  mount(it, past = false) {
    const busy = this.log.querySelector('.ws-busy')
    if (it.kind === 'user') {
      this.endBox()
      this.segStart = performance.now()
      this.segStartAt = it.at ?? Date.now()
      this.log.insertBefore(it.node, busy)
      return
    }
    if (it.kind === 'error' || (it.kind === 'notice' && !past && !this.busy && !this.box)) {
      if (it.kind === 'error') this.endBox({ error: true })
      this.log.insertBefore(it.node, busy)
      return
    }
    if (!this.box) {
      const el = document.createElement('details')
      el.className = 'msg turn-work'
      el.open = true
      el.innerHTML = '<summary></summary><div class="tw-body"></div>'
      this.box = { el, body: el.lastChild, t0: this.segStart ?? performance.now(), startMs: past ? this.segStartAt ?? null : this.turn?.epoch ?? Date.now(), live: this.busy && !past, done: false, ms: null, endMs: null, changes: new Map() }
      this.boxHead(this.box)
      this.log.insertBefore(el, busy)
    }
    it.box = this.box
    this.box.body.appendChild(it.node)
  }

  /* 턴 머리 (변경)
   * 변경 전 정책: 끝난 턴은 "{소요} 작업함", 시각을 몰랐던 기록 턴은 "작업 과정" 뿐이라 언제 작업인지 알 수 없었다.
   * 변경 후 정책: 시작–끝 시각을 알면 "{whenText(시작)} – {whenText(끝)} · {소요} 작업함". 못 알면 종전 문구.
   *   진행 중 문구("작업 중 · …")는 그대로. 웹·데스크탑·CLI 같은 규칙.
   * 변경 이유: 나중에 응답을 확인하면 언제 작업한 건지 헷갈림 (소유자 요청).
   * 영향 범위: 과정 상자 머리 글자. 접기·펼치기 동작은 그대로. */
  boxHead(b) {
    b.el.querySelector('summary').textContent = b.done
      ? (b.ms != null
        ? (b.startMs != null && b.endMs != null ? `${whenText(b.startMs)} – ${whenText(b.endMs)} · ${durKo(b.ms)} 작업함` : `${durKo(b.ms)} 작업함`)
        : '작업 과정')
      : b.live ? `작업 중 · ${durKo(performance.now() - b.t0)}` : '작업 과정'
  }

  /** 구간을 닫는다: 마지막 답을 꺼내고, 변경 파일 줄을 달고, 접는다 (mount 주석) */
  endBox({ error = false } = {}) {
    const b = this.box
    if (!b) return
    this.box = null
    const kids = this.items.filter((x) => x.box === b)
    const last = kids[kids.length - 1]
    let after = b.el
    if (last?.kind === 'assistant') {
      this.log.insertBefore(last.node, b.el.nextSibling)
      last.box = null
      after = last.node
      const answers = kids.filter((x) => x.kind === 'assistant')
      if (answers.length > 1) {
        last.turnText = answers.map((x) => x.text).join('\n\n')
        const btn = last.node.querySelector('[data-msg-act="turn-copy"]')
        if (btn) btn.hidden = false
      }
    }
    if (b.changes.size) after.after(this.filesNode(b.changes))
    b.done = true
    if (b.live) {
      b.ms = performance.now() - b.t0
      b.endMs = Date.now()
    } else {
      // 기록 턴: 멤버 줄의 로그 시각으로 끝·소요를 낸다 (시각 없는 옛 데몬은 null 유지)
      const ats = kids.map((x) => x.at).filter((x) => x != null)
      b.endMs = ats.length ? Math.max(...ats) : null
      b.ms = b.startMs != null && b.endMs != null ? Math.max(0, b.endMs - b.startMs) : null
    }
    if (kids.length === (last?.kind === 'assistant' ? 1 : 0)) {
      /* 과정이 없는 턴(답 하나)도 턴 시각은 남긴다 (새)
       * 변경 전 정책: 과정 상자를 지워서 턴 시작–끝·소요가 사라졌다.
       * 변경 후 정책: 상자는 지우되 그 자리에 옅은 메타 줄 한 줄을 남긴다. 웹·데스크탑·CLI 같은 규칙.
       * 변경 이유: 나중에 응답을 확인하면 언제 작업한 건지 헷갈림 (소유자 요청).
       * 영향 범위: 답만 있는 턴의 답 위 한 줄. 과정 있는 턴은 상자 머리가 그대로. */
      if (b.startMs != null && b.endMs != null && b.ms != null) {
        const m = document.createElement('div')
        m.className = 'turn-meta small muted'
        m.textContent = `${whenText(b.startMs)} – ${whenText(b.endMs)} · ${durKo(b.ms)} 작업함`
        this.log.insertBefore(m, last?.kind === 'assistant' ? last.node : b.el.nextSibling)
      }
      b.el.remove(); return
    }
    this.boxHead(b)
    if (last?.kind === 'assistant' && !error && !b.el.dataset.touched) b.el.open = false
    if (this.follow && !this.bulk) this.followDown()
  }

  /** 구간의 변경 파일 — 접힌 "파일 N개 변경 · +A −D", 펼치면 경로마다 (누르면 탐색기에서 연다) */
  filesNode(changes) {
    let add = 0
    let del = 0
    for (const c of changes.values()) { add += c.add; del += c.del }
    const d = document.createElement('details')
    d.className = 'ws-turn-files'
    d.innerHTML = `<summary>파일 ${commas(changes.size)}개 변경 · <b class="add">+${commas(add)}</b> <b class="del">−${commas(del)}</b></summary>`
      + [...changes.entries()].map(([p, c]) => `<a href="#" class="tf-row" data-open-path="${esc(p)}" title="탐색기에서 열기"><span class="ellipsis">${esc(this.relPath(p))}</span><b class="add">+${commas(c.add)}</b><b class="del">−${commas(c.del)}</b></a>`).join('')
    return d
  }

  /** 답 글이 흐르는 동안은 세 점을 숨긴다 (진행 줄의 시간은 그대로) */
  markTyping() {
    const row = this.log.querySelector('.ws-busy')
    const last = this.items[this.items.length - 1]
    row?.classList.toggle('typing', last?.kind === 'assistant' && !!last.text)
  }

  /** 추론이 끝났다(추론이 아닌 다음 이벤트) — 걸린 시간을 머리에 */
  closeReasoning() {
    const it = this.thinking
    if (!it) return
    this.thinking = null
    if (it.t1 == null) { it.t1 = performance.now(); this.paint(it) }
  }

  /* 미니맵 (새) — 대화(내 말·답·생각·오류·안내)에만 표시를 남기고 도구 출력은 뺀다. 누르면 그 메시지가
   * 화면 맨 위에 딱 붙지 않게 살짝 아래에 뜨게 한다. 앱의 미니맵과 같은 규칙 (소유자 2026-11-12). */
  /* 미니맵은 한 프레임에 한 번만 다시 그린다 (기록을 다시 그릴 때 줄마다 그리지 않게). 줄 번호는 한 번에 센다 — 예전엔
   *   표시마다 indexOf 로 찾아 줄이 많을수록 느려졌다. 긴 대화(80줄 넘음)는 오래된 줄을 화면에 없을 때 그리지 않는다(CSS .long) */
  renderMap() {
    if (this.mapFrame) return
    this.mapFrame = requestAnimationFrame(() => { this.mapFrame = 0; this.drawMap() })
  }

  drawMap() {
    const rail = this.el.querySelector('.ws-map')
    if (!rail) return
    this.log.classList.toggle('long', this.items.length > 80)
    const marks = []
    this.items.forEach((it, i) => { if (it.kind !== 'toolGroup' && it.node) marks.push([it, i]) })
    rail.hidden = marks.length <= 4
    if (rail.hidden) { rail.innerHTML = ''; return }
    // 가용 높이에 맞춰 표시 수·크기를 줄인다 — 짧은 창에서 표시가 잘리지 않게 (처리메모 13)
    const wrap = this.el.querySelector('.ws-logwrap')
    const fit = mapFit(marks.length, (wrap?.clientHeight || 0) * 0.78)
    const stride = Math.max(1, Math.ceil(marks.length / fit.limit))
    rail.style.setProperty('--map-scale', String(fit.scale))
    rail.innerHTML = marks
      .filter((_, i) => i % stride === 0)
      .map(([it, i]) => {
        const cls = it.kind === 'user' ? 'me' : it.kind === 'error' ? 'err' : it.kind === 'reasoning' ? 'think' : it.kind === 'assistant' ? 'ans' : ''
        const tip = String(it.text || '').split('\n')[0].slice(0, 80)
        return `<button type="button" class="ws-map-mark ${cls}" data-map="${i}" title="${esc(tip)}" aria-label="${esc(tip)}"></button>`
      })
      .join('')
  }

  /* 도구 줄 넣기 (이식): 마지막 항목이 묶음이면 거기에 쌓고, 아니면 새 묶음을 연다. 답·안내가 오면 묶음이 끊긴다(add 가 일반 항목을 넣으므로). */
  addTool(line, past = false, at = null) {
    const stick = this.follow
    const last = this.items[this.items.length - 1]
    if (last && last.kind === 'toolGroup') {
      last.lines.push(line)
      if (last.at == null && at != null) last.at = at
      this.paint(last)
      if (stick && !this.bulk) this.followDown()
      return last
    }
    this.finishText()
    const it = { kind: 'toolGroup', lines: [line] }
    if (at != null) it.at = at
    else if (!past) it.at = Date.now()
    it.node = this.node(it)
    this.mount(it, past)
    this.items.push(it)
    this.paint(it)
    if (!this.bulk) {
      this.renderMap()
      this.markTyping()
      this.el.querySelector('.ws-placeholder').hidden = true
      if (stick) this.followDown()
    }
    return it
  }

  /** 글 조각은 같은 종류의 마지막 줄에 이어 붙인다 */
  append(kind, delta) {
    const last = this.items[this.items.length - 1]
    if (!last || last.kind !== kind) { this.add(kind, delta); return }
    last.text += delta
    // 글 조각마다 다시 그리지 않고 한 프레임에 한 번 (긴 답을 마크다운으로 그려도 화면이 버벅이지 않게)
    if (this.painting) return
    this.painting = requestAnimationFrame(() => {
      this.painting = 0
      const stick = this.follow
      this.paint(last)
      this.markTyping()
      if (stick) this.followDown()
    })
  }

  /* 진행 줄 (변경, 2026-11-14)
   * 변경 전 정책: 응답 중엔 대화 맨 아래에 세 점만 보였다. 걸린 시간은 메트릭 상자를 열어야 보였다.
   * 변경 후 정책: 세 점 옆에 "작업 중 · m:ss" 를 1초마다 고친다(턴 시작부터). 답 글이 흐르는 동안은 세 점만 숨기고 시간은 둔다.
   *   확인 카드가 떠 있는 동안은 진행 줄을 숨긴다. 응답이 끝나면 추론 시간·마지막 도구 묶음(완료형)·과정 상자를 마무리하고
   *   미뤄 둔 미리보기(html·svg)를 그린다. 탭 제목 앞에 "작업 중 · " / "승인 대기 · " 를, 탭이 숨은 채 끝나면 "완료 · " 를 붙인다.
   * 변경 이유: 얼마나 돌고 있는지 바로 보이게 (2026-11-14). xita 데스크탑과 같은 글자.
   * 영향 범위: xita 웹 채팅 대화 맨 아래 줄과 탭 제목. */
  setBusy(on) {
    const was = this.busy
    this.busy = on
    this.log.querySelector('.ws-busy')?.remove()
    clearInterval(this.ticker)
    this.ticker = null
    const last = this.items[this.items.length - 1]
    if (was && !on) {
      this.closeReasoning()
      if (last?.kind === 'assistant' || last?.kind === 'toolGroup') this.paint(last)
      this.endBox()
    }
    if (on) {
      this.turnErr = false
      this.log.appendChild(Object.assign(document.createElement('div'), {
        className: 'ws-busy',
        innerHTML: '<span class="ws-dots" role="status" aria-label="응답 기다리는 중"><i></i><i></i><i></i></span><span class="ws-elapsed"></span>',
      }))
      this.tick()
      this.ticker = setInterval(() => this.tick(), 1000)
      // 새 턴이 시작하면 따라가기 상태와 무관하게 맨 아래로 — 보낸 말과 작업중이 바로 보이게 (2026-12-03)
      // 이미 응답 중에 다시 부를 때(진행 줄을 다시 그림)는 내리지 않는다 — 올려 읽던 자리를 두게 (2026-12-20)
      if (!was) this.toBottom()
    }
    chatTitle.set(this, on ? (this.approvals.length ? 'approval' : 'busy') : was && document.hidden ? 'done' : null)
    this.renderHead()
  }

  /** 1초마다: 진행 줄 시간 · 과정 상자 머리 */
  tick() {
    if (!this.busy) return
    const row = this.log.querySelector('.ws-busy')
    if (row) {
      row.hidden = this.approvals.length > 0 || this.questions.length > 0
      row.querySelector('.ws-elapsed').textContent = `작업 중 · ${clockText(performance.now() - (this.turn?.started ?? performance.now()))}`
    }
    if (this.box && !this.box.done) this.boxHead(this.box)
  }

  /*
   * 변경 전 정책: 응답 중 ↩·보내기는 steer(지금 턴에 끼워 넣기), Tab·'대기열' 단추가 queue 였고, 대기열은 입력창 위 한 줄 글자로만 보였다.
   *   멈춤은 글자 단추였다. 그림(PNG·JPEG·GIF·WebP)만 붙일 수 있었다.
   * 변경 후 정책: 응답 중 ↩·보내기는 기본 queue — 입력창 바로 위에 메시지가 카드로 쌓이고, 카드마다 ⚡ 지금 반영(steer)·고치기·빼기가 있다.
   *   응답이 끝나면 차례로 보낸다. 반영 못 한 steer 는 queue 맨 앞으로 옮긴다. 멈추면 queue 는 입력창으로 돌려놓는다. 멈춤은 아이콘 단추.
   *   명령(/·!)은 응답 중에 보내지 않는다. 첨부는 그림이면 모델에 그대로, 그 밖의 파일은 데몬이 작업 폴더 `.xita/attachments/` 에
   *   저장하고 그 경로를 메시지 끝에 적어 에이전트가 읽게 한다. 그림·파일이 붙은 말은 지금 반영하지 않고 queue 로만 간다.
   * 변경 이유: 보통의 에이전트 채팅처럼 쌓아 두고 골라 반영하게, 파일도 붙이게 (소유자 요청 2026-11-03).
   * 영향 범위: xita 웹 제품 채팅 입력창. 응답 중이 아닐 때 보내기는 전과 같다(첨부 경로 줄만 더해짐).
   */
  async send(text) {
    let input = text.trim()
    const images = this.images
    const files = this.files
    if ((!input && !images.length && !files.length) || !this.sid) return
    this.suggestion = null
    this.renderSuggest()
    if (this.busy) { this.enqueue(text); return }
    if ((input.startsWith('/') || input.startsWith('!')) && !images.length && !files.length) { await this.command(input); return }
    if (!input) input = images.length ? '(image)' : '첨부한 파일을 봐 주세요.'
    this.images = []
    this.files = []
    this.renderAttach()
    const full = withFiles(input, files)
    this.add('user', images.length ? `${full}\n[그림 ${images.length}장]` : full)
    this.toBottom()
    await this.stream(full, images)
  }

  /** 응답이 끝나면 보낼 말로 넣는다 (응답 중이 아니면 바로 보낸다) */
  enqueue(text) {
    const input = text.trim()
    const images = this.images
    const files = this.files
    if (!input && !images.length && !files.length) return
    this.suggestion = null
    this.renderSuggest()
    if (!this.busy) { guard(() => this.send(text)); return }
    if (input.startsWith('/') || input.startsWith('!')) { this.add('notice', '응답 중에는 명령을 보낼 수 없습니다 · 멈춘 뒤 보내 주세요'); this.input.value = text; return }
    this.images = []
    this.files = []
    this.renderAttach()
    // 데몬 대기열에 바로 넣는다 (2026-12-21) — 턴이 끝나면 데몬이 순서대로 돌린다
    const full = withFiles(input || (images.length ? '(image)' : '첨부한 파일을 봐 주세요.'), files)
    const seen = this.queueSeen
    guard(async () => {
      let res
      try {
        res = await openStream('POST', `/v1/sessions/${enc(this.sid)}/turn`, { input: full, images, origin: this.origin })
      } catch (e) {
        // 넣지 못했다 — 칸에 그대로 되돌려 잃지 않게
        this.input.value = [full, this.input.value].filter(Boolean).join('\n')
        this.autosize()
        throw e
      }
      if (res.status === 202) {
        // 대기열에 들어갔다 — 카드는 queue 이벤트로 맞추지만, 지켜보기가 끊겨 아직 못 받았으면 응답으로 바로 띄운다
        const v = await res.json().catch(() => null)
        if (v?.id != null && this.queueSeen === seen && !this.queued.some((m) => m.id === v.id)) {
          this.queued.push({ id: v.id, input: full, images: images.map(() => ({})), files: [], shown: false, server: true })
          this.renderComposer()
        }
        return
      }
      // 보내는 사이 앞 턴이 끝나 이 요청이 바로 돌았다 — 앞 턴 정리를 (길어도 2초) 기다린 뒤 내 말을 그리고 응답 스트림을 내 턴으로 그린다
      for (let i = 0; i < 40 && this.busy; i++) await new Promise((r) => setTimeout(r, 50))
      this.add('user', images.length ? `${full}\n[그림 ${images.length}장]` : full)
      this.toBottom()
      await this.stream(full, images, res)
    })
  }

  /** 응답이 끝난 뒤: 반영 못 한 steer 는 다시 보낸다 — 세션이 쉬고 있으면 바로 돌고, 다음 대기열 턴이 이미 도는 중이면 데몬 대기열에 쌓인다.
   *  대기열 자체는 데몬이 가지고 이어 보내므로(2026-12-21) 여기서 보내지 않는다 */
  async afterTurn() {
    const leftover = this.steering
    this.steering = []
    for (const input of leftover) this.enqueue(input)
  }

  /** `opened` 가 있으면(대기열에 넣으려 보낸 요청이 바로 돌아온 스트림) 연결 없이 그것을 그린다 */
  async stream(input, images, opened) {
    this.lastReason = ''
    this.turn = newTurn()
    this.adoptOwn = false
    this.setBusy(true)
    /* 끊긴 내 턴 알아채기 (변경, 2026-12-26)
     * 변경 전 정책: 끝 이벤트(summary·error) 없이 스트림이 닫혀도 턴이 끝난 것으로 봤고, 신호 없이 죽은 연결은 알아채지 못했다.
     *   끊긴 뒤 데몬 확인(adopt)까지 실패하면 지켜보기가 내 턴을 계속 걸러, 턴이 도는데 작업 중 표시가 없었다.
     * 변경 후 정책: 끝 이벤트가 없었거나 SSE_IDLE 동안 조용하면 끊긴 것으로 보고, 그때부터 다음 턴을 보낼 때까지 내 턴도
     *   지켜보기로 받는다(adoptOwn). 새로고침 단추가 끊은 것(taken)이면 정리는 refresh 가 한다.
     * 변경 이유: 작업 중 표시가 안 보이고 페이지를 새로고침해야 보임 (소유자 2026-12-26).
     * 영향 범위: xita 웹 채팅에서 내 턴 스트림이 끝 이벤트 없이 끊긴 경우. 정상으로 끝난 턴은 전과 같다. */
    const own = new AbortController()
    let lost = false
    let taken = false
    let ended = false
    try {
      const res = opened ?? await openStream('POST', `/v1/sessions/${enc(this.sid)}/turn`, { input, images, origin: this.origin })
      this.ownStream = own
      await readSse(res, (name, data) => {
        if (name === 'summary' || name === 'error') ended = true
        this.handle(name, data)
      }, { idle: SSE_IDLE, signal: own.signal })
      lost = !ended
    } catch (e) {
      taken = own.signal.aborted
      if (taken) return
      // HTTP 응답이 아닌 실패(연결 끊김)면 데몬에서 턴이 아직 돌 수 있다
      lost = !e.status
      /* 끊김 안내 (변경, 2026-12-03)
       * 변경 전 정책: 스트림이 끊기면 브라우저 원문 오류("network error")를 빨간 오류 줄로 그대로 띄웠다.
       *   백그라운드·잠금·네트워크 전환으로 SSE 가 끊긴 경우 adopt 가 데몬 쪽 턴을 다시 맞추므로 동작은 정상이었다.
       * 변경 후 정책: 연결 끊김(lost)은 무서운 원문 대신 옅은 안내 한 줄로 알리고, 대화를 다시 맞추면(apply) 자동으로 지운다.
       *   데몬이 실제로 돌려준 오류(HTTP status 있음)는 전처럼 빨간 오류 줄로 보인다.
       * 변경 이유: 탭을 나갔다 들어오면 가끔 network error 가 떠 놀랍다 (소유자 2026-12-03). 새로고침하면 사라지던 무해한 안내.
       * 영향 범위: 연결 끊김으로 턴 스트림이 끊긴 경우의 표시만. 실제 오류·기록은 그대로. */
      /* 이미 도는 턴이 있을 때 (새, 2026-12-05)
       * 변경 전 정책: 다른 화면·끊긴 화면의 턴이 세션을 쥐고 있으면(409) 빨간 오류 줄만 남고 보낸 말은 사라졌다.
       * 변경 후 정책: 보낸 말을 대기열 맨 앞에 넣고 그 턴을 이어 받는다(adopt). 그 턴이 끝나면 대기열로 보낸다.
       * 변경 이유: 사용자 2026-12-05 — 데몬 재시작 뒤 409 로 진행이 안 됨, 화면 전체 근본 점검 (감사 W1).
       * 영향 범위: xita 웹 채팅 보내기가 409 일 때만. */
      if (e.status === 409) {
        // 데몬이 아는 도는 턴이 없는데 세션이 잠겨 있다(멈춘 워커) — 대기열에도 못 넣는 상태라 글을 칸에 되돌린다 (2026-12-21)
        this.input.value = [input, this.input.value].filter(Boolean).join('\n')
        this.autosize()
        this.add('notice', '이 대화에서 응답이 이미 진행 중입니다 · 멈춤 뒤 다시 보내 주세요')
        lost = true
      } else if (lost) this.dropNotice = this.add('notice', '연결이 끊겼다가 다시 붙는 중 — 대화를 다시 맞추고 있습니다')
      else this.add('error', e.message || String(e))
    } finally {
      if (!taken) {
        this.ownStream = null
        this.adoptOwn = lost
        // 턴이 끝나면 남은 확인·질문 카드를 닫는다
        this.approvals = []
        this.questions = []
        this.setBusy(false)
        // 이번 턴에 생긴 서브에이전트 하위 세션을 대화 꼭대기 목록에 반영한다
        this.renderSubsIndex()
      }
    }
    const failed = this.turnErr
    this.playNext()
    if (lost) { await this.adopt(); return }
    this.notify(failed ? '오류로 멈췄습니다' : '응답을 마쳤습니다')
    if (this.steering.length) { await this.afterTurn(); return }
    await this.refreshSessions().catch(() => {})
    // 대화로 바뀐 할 일·현황·승인 요청을 따라간다
    loadWorkspace().then(() => renderNav(route())).catch(() => {})
    this.refreshOwner()
    // 마지막 응답 뒤 다음 말 제안을 물어 온다 (CLI 와 같은 것)
    this.refreshSuggest()
    loadPortfolio().catch(() => {})
  }

  handle(name, data) {
    let v = {}
    try { v = JSON.parse(data) } catch {}
    turnEvent(this.turn, name, v)
    if (name !== 'reasoning') this.closeReasoning()
    switch (name) {
      case 'text': this.append('assistant', v.text || ''); break
      case 'reasoning': this.append('reasoning', v.text || ''); break
      /* 도구 묶음 (이식, CLI tui.rs push_tool 과 같은 규칙): 연속된 도구 호출·결과를 한 묶음으로 접는다 (머리는 공통 규칙).
       *   호출 인자는 비밀 키·긴 본문을 가려 보인다(화면만 — 모델·기록은 그대로) */
      case 'tool/call': {
        const raw = String(v.arguments || '')
        const args = redactArgs(raw).slice(0, 160)
        const tool = v.name || ''
        // 다시 붙은 지켜보기가 다시 보낸 카드(replay)는 대화에 이미 있는 호출이라 줄을 또 쓰지 않는다 — 카드만 띄운다
        if (!v.replay) this.addTool({ text: `→ ${tool}${args ? ` ${args}` : ''}`.trimEnd(), name: tool, path: toolKind(tool) === 'change' ? argPath(raw) : null })
        // 에이전트의 질문 — 이 호출 id 로 질문 카드를 띄운다 (답은 /answer, renderQuestion 주석)
        if (tool === 'ask_user') this.addQuestion(v.id, raw)
        break
      }
      case 'tool/result': {
        const outcome = v.outcome == null ? '' : String(v.outcome)
        const content = String(v.content || '')
        const lines = content ? content.split('\n').length : 0
        const tool = v.name || ''
        const err = outcome !== 'OK'
        const change = !err && toolKind(tool) === 'change' ? fileChange(content) : null
        // agent 결과 꼬리의 session <id> — 결과 줄에서 그 하위 세션 기록을 열게
        const sub = tool === 'agent' ? (content.match(/session (\S+)\]\s*$/) || [])[1] : null
        const g = this.addTool({ text: `← ${tool} ${outcome} · ${lines}줄 ${content.length}자`, name: tool, err, change, out: toolOut(tool, content, err), sub })
        // 질문 도구가 끝났으면(다른 화면이 먼저 답함·답할 사람 없음·오류) 카드를 닫는다
        if (tool === 'ask_user') this.dropQuestion(v.id)
        // 이 구간의 변경 파일 (턴 끝에 "파일 N개 변경" 으로)
        if (change && g.box) {
          const c = g.box.changes.get(change.path) || { add: 0, del: 0 }
          c.add += change.add
          c.del += change.del
          g.box.changes.set(change.path, c)
        }
        // 승인 요청을 남긴 도구면 채팅 안 승인 카드를 바로 띄운다
        if (JSON.stringify(v.outcome ?? '').includes('"approval"')) this.refreshOwner()
        // 보고함 카드를 바꿨으면 제안 막대·보고함 배지·보고함 탭을 즉시 다시 읽는다
        if (!err && tool === 'xita_desk_act') loadDesk().then(() => paintDesk()).catch(() => {})
        break
      }
      /* 서브에이전트 진행 (변경)
       * 변경 전 정책: subagent/start 가 와도 도구 묶음이 기본 접힘 상태였고, progress 는 도구 이름만 표시했다.
       * 변경 후 정책: subagent/start 시 도구 묶음을 자동으로 펼치고(paintTools), subagent/progress 의 작업 대상
       *   요약(detail)까지 함께 실시간 갱신한다.
       * 변경 이유: 서브에이전트 진행 내역을 클릭 없이 바로 확인할 수 있게.
       * 영향 범위: xita 웹 채팅 도구 묶음 펼침과 서브에이전트 진행 줄 표시. */
      case 'subagent/start': {
        const label = v.description || v.kind || 'subagent'
        this.addTool({ text: `▸ ${label} · 시작`, name: 'subagent', sub: v.session, label })
        break
      }
      case 'subagent/progress': {
        const g = [...this.items].reverse().find((x) => x.kind === 'toolGroup' && x.lines.some((l) => l.sub === v.session))
        const l = g?.lines.find((x) => x.sub === v.session)
        if (!l) break
        const tool = v.last_tool ? (v.detail ? `${v.last_tool} ${v.detail}` : v.last_tool) : ''
        l.text = `▸ ${l.label} · ${v.steps ?? 0}단계 · ${v.tool_calls ?? 0}도구${tool ? ` · ${tool}` : ''}`
        if (l.node) l.node.textContent = l.text
        break
      }
      case 'request/retry': this.add('notice', `다시 시도 ${v.attempt ?? ''}`); break
      case 'notice': this.add('notice', v.text || ''); break
      case 'request/error': this.add('error', v.message || ''); break
      case 'request/fallback': {
        this.add('notice', `${v.from || ''} 실패 · ${v.to || ''} 로 이어서`)
        // 폴백 턴 동안 머리줄 모델도 넘어간 모델로 (턴 끝 summary 가 다시 맞춘다)
        const i = (v.to || '').indexOf('/')
        if (i > 0) {
          Object.assign(this.status, { provider: v.to.slice(0, i), model: v.to.slice(i + 1) })
          this.renderHead()
        }
        break
      }
      case 'stop/blocked': this.add('notice', `멈춤 막힘: ${v.reason || ''}`); break
      case 'steered': {
        const i = this.steering.indexOf(v.text)
        if (i >= 0) this.steering.splice(i, 1)
        break
      }
      /* 답이 와서 닫힌 카드 (새, 2026-11-16)
       * 변경 전 정책: 다른 화면이 질문·승인에 먼저 답해도 이 화면의 카드는 도구 결과(승인은 도구가 끝날 때)까지 남았다.
       * 변경 후 정책: 데몬이 보내는 `card/closed {id, kind}` 를 받으면 그 id 의 확인·질문 카드를 닫는다 (이미 닫았으면 그대로).
       * 변경 이유: 남은 리스크 정리 — 답이 끝난 카드가 다른 화면에 남지 않게 (소유자 2026-11-16).
       * 영향 범위: xita 웹 채팅의 확인·질문 카드. */
      case 'card/closed':
        if (this.approvals.some((a) => a.id === v.id)) {
          this.approvals = this.approvals.filter((a) => a.id !== v.id)
          this.renderApproval()
        }
        this.dropQuestion(v.id)
        break
      case 'approval/request':
        // 다시 붙은 지켜보기 스트림이 같은 요청을 또 보내도 한 번만 (id 로 거른다)
        if (this.approvals.some((a) => a.id === v.id)) break
        this.approvals.push({ id: v.id, name: v.name, summary: v.summary || '', scope: v.scope || null, seq: ++this.cardSeq })
        this.renderApproval()
        if (!this.watching) this.notify('승인을 기다립니다')
        break
      /* 컨텍스트 미터 스텝별 갱신 (새, 2026-11-20)
       * 변경 전 정책: 컨텍스트 사용량을 턴 종료 summary에서만 갱신했다 — 긴 턴 도중엔 옛 값, 압축 실패 턴은 summary가 없어 미터 동결.
       * 변경 후 정책: 매 스텝 오는 step/end 의 실측 usage로 미터를 갱신한다 (CLI TUI 와 같은 방식).
       * 변경 이유: 보이는 사용량이 낮은데 ContextOverflow 로 중단되는 문제 (소유자 보고 2026-11-20).
       * 영향 범위: xita 웹 채팅의 컨텍스트 링·메트릭 표시. summary 갱신은 그대로. */
      /* 자동 handoff (새, 2026-11-20)
       * 변경 전 정책: 턴이 세션을 바꾸는 경로가 없어 화면 sid 가 고정이었다.
       * 변경 후 정책: Runner 가 컨텍스트 한도로 handoff 하면 session/handoff 이벤트로 sid 를 바꾸고 새 세션에서 턴을 이어간다.
       * 변경 이유: 브리프 ④ — 압축으로도 안 되면 새 세션으로 자동 이어가기 (소유자 요청 2026-11-20).
       * 영향 범위: xita 웹 채팅. 도는 턴의 스트림은 그대로 유지되고, 다음 턴·명령은 새 세션으로 간다. */
      case 'session/handoff':
        if (v.to) {
          this.sid = v.to
          this.status.session = v.to
          this.rememberSid()
          this.add('notice', `컨텍스트 한도 — 새 세션에서 이어갑니다 (${v.from} → ${v.to})`)
          this.refreshSessions().catch(() => {})
          this.renderHead()
          // 지켜보기도 새 세션으로 다시 붙는다 — 옛 sid 루프는 sid 가 바뀌면 끝나 다시 붙지 않았다 (감사 W3, 2026-12-05)
          this.watch()
        }
        break
      case 'step/end': {
        const u = v.usage || {}
        if (u.input_tokens > 0 && this.status.ctx_window) {
          this.status.ctx_used = u.input_tokens
          this.renderHead()
        }
        break
      }
      case 'summary':
        this.lastReason = v.reason || ''
        Object.assign(this.status, { provider: v.provider, model: v.model, effort: v.effort || 'default', ctx_used: v.context_used, ctx_window: v.context_window })
        if (v.reason === 'MaxSteps') this.add('notice', `step 한도(${v.steps})에 걸려 멈춤 · "계속" 이라고 보내면 이어서 한다`)
        else if (v.reason === 'Repeating') this.add('notice', '같은 호출을 같은 결과로 반복해서 멈춤 · "계속" 이라고 보내면 이어서 한다')
        else if (v.reason && v.reason !== 'Completed') this.add('notice', `끝남: ${v.reason}`)
        this.renderHead()
        break
      case 'error': this.add('error', v.error || data); break
    }
  }

  cancel() {
    if (this.sid) post(`/v1/sessions/${enc(this.sid)}/cancel`).catch(() => {})
  }

  /* 끊긴 내 턴 이어 받기 (새, 2026-11-14)
   * 변경 전 정책: 내 턴 스트림이 끊기면 오류 한 줄을 남기고 응답 중 표시를 풀었다. 데몬에서 턴이 계속 돌아도 그 뒤 출력은
   *   지켜보기가 내 턴을 걸러서 대화를 다시 열 때까지 보이지 않았다.
   * 변경 후 정책: 세션이 아직 도는 중이면(`GET /v1/sessions/{id}` 의 busy) 지켜보기로 내 턴을 이어 받아 그린다.
   *   데몬이 응답하지 않으면 연결 끊김으로 두고(다시 붙으면 대화를 다시 읽는다), 턴이 끝났으면 대화를 다시 읽고 대기열을 보낸다.
   * 변경 이유: 잠깐 끊겨도 진행이 계속 보이게 (2026-11-14).
   * 영향 범위: xita 웹 채팅에서 내 턴 스트림이 HTTP 응답 없이 끊겼을 때만. */
  async adopt() {
    let s = null
    // 확인하지 못하면 지켜보기를 새로 붙인다 — 붙으면 도는 턴을 데몬이 다시 알려 준다 (stream 의 2026-12-26 주석)
    try { s = await get(`/v1/sessions/${enc(this.sid)}`) } catch { this.setConn(false); this.watch(); return }
    if (s?.busy && !this.busy) {
      this.adoptOwn = true
      this.watching = true
      this.turn ??= newTurn()
      this.setBusy(true)
      this.renderComposer()
      return
    }
    await this.reload()
    if (this.steering.length) await this.afterTurn()
  }

  /* 알림 (새, 2026-11-14)
   * 변경 전 정책: 다른 탭·창을 보고 있으면 응답이 끝났는지·승인을 기다리는지 알 수 없었다.
   * 변경 후 정책: 이 화면이 보낸 턴이 끝나거나(응답을 마쳤습니다 · 오류로 멈췄습니다) 확인을 기다리면(승인을 기다립니다), 탭을 보고
   *   있지 않을 때 브라우저 알림 "xita — {대화 제목}: …" 을 띄운다. 알림 권한은 처음 보낼 때 한 번 묻는다. https·localhost 에서만.
   * 변경 이유: 기다리는 동안 다른 일을 하게 (2026-11-14). xita 데스크탑과 같은 문구.
   * 영향 범위: xita 웹 채팅. 다른 화면이 돌린 턴은 알리지 않는다. */
  notify(what) {
    const title = this.sessions.find((s) => s.id === this.sid)?.title || (this.id ? productName(this.id) : '') || '대화'
    chatNotify(`${clip(title, 40)}: ${what}`)
  }

  /** 갈라치기 — 이 대화를 새 세션으로 복사해 거기서 잇는다 (`/fork`) */
  async fork() {
    if (this.busy) throw new ApiError('응답이 끝난 뒤 갈라칠 수 있습니다')
    await this.command('/fork')
  }

  /** 이름 바꾸기 (`/rename`) — 대화 목록·탭 제목에 보인다 */
  async rename() {
    if (!this.sid) return
    const cur = this.sessions.find((s) => s.id === this.sid)?.title || ''
    const t = prompt('이 대화의 이름', cur)?.trim()
    if (!t || t === cur) return
    await this.command(`/rename ${t}`)
    await this.refreshSessions()
  }

  /** 대화 전체 복사 — xita 데스크탑과 같은 모양 ("나: …" · "xita: …", 그 밖의 줄은 글 그대로, 빈 줄로 잇는다) */
  copyAll() {
    const text = this.items.map((it) => (it.kind === 'user' ? `나: ${it.text}` : it.kind === 'assistant' ? `xita: ${it.text}` : it.kind === 'toolGroup' ? toolGroupHeader(it.lines) : it.text)).join('\n\n')
    copyText(text).then((ok) => ok ? toast('대화를 복사했습니다', 'ok') : prompt('복사하세요', text))
  }

  errorAction(what, el) {
    const it = this.items.find((x) => x.node === el.closest('.msg'))
    if (!it) return
    if (what === 'copy') copyText(it.text).then((ok) => ok ? toast('오류를 복사했습니다', 'ok') : prompt('복사하세요', it.text))
    else if (what === 'more') openModal(`<div class="card-head"><h3>오류 자세히</h3><button class="btn ghost sm" data-close>닫기</button></div><pre class="ws-err-full">${esc(it.text)}</pre>`)
    else if (what === 'retry') guard(() => this.retry(it))
  }

  /** 다시 시도 — 이 오류 앞의 내 말을 첨부 없이 다시 보낸다 (명령이면 명령으로) */
  async retry(errIt) {
    if (this.busy) throw new ApiError('응답이 끝난 뒤 다시 시도하세요')
    const i = this.items.indexOf(errIt)
    const user = this.items.slice(0, i).reverse().find((x) => x.kind === 'user')
    if (!user) throw new ApiError('다시 보낼 말이 없습니다')
    const text = user.text.replace(/\n\[그림 \d+장\]$/, '')
    if (text.startsWith('/') || text.startsWith('!')) { await this.command(text); return }
    this.add('user', text)
    this.toBottom()
    await this.stream(text, [])
  }

  /* 대화 목록 (변경, 2026-11-14)
   * 변경 전 정책: 머리줄 메뉴에 최근 30개를 48자로 잘라 보였다. 찾기·상태 표시가 없었다.
   * 변경 후 정책: 찾기 칸이 있는 상자에 이 폴더의 대화(최근 50개)를 보인다. 제목은 두 줄까지 그대로, 오른쪽에 "작업 중" 또는
   *   마지막으로 바뀐 때. ↑↓ 고르기 · ↩ 열기. 열 때 목록을 다시 읽어 상태를 맞춘다.
   * 변경 이유: 대화를 찾아 들어가고 도는 대화를 알아보게 (2026-11-14).
   * 영향 범위: xita 웹 채팅 머리줄의 대화 고르기. */
  sessionsPopover(anchor) {
    const m = showPopover(anchor, '<div class="ws-sess"><input type="text" class="ws-sess-filter" placeholder="대화 찾기" autocomplete="off" aria-label="대화 찾기"><div class="ws-sess-list" role="listbox"></div></div>')
    const f = m.querySelector('.ws-sess-filter')
    const list = m.querySelector('.ws-sess-list')
    let rows = []
    let at = 0
    const draw = () => {
      if (!m.isConnected) return
      const q = f.value.trim().toLowerCase()
      rows = [...(q ? [] : [{ id: null }]), ...this.sessions.filter((s) => !q || String(s.title || s.id).toLowerCase().includes(q))]
      at = Math.max(0, Math.min(at, rows.length - 1))
      // 목록을 다시 읽는 동안에는 맨 위에 진행 줄을 둔다 (2026-11-30) — 캐시된 행은 그대로 보이고, 읽는 중임만 알린다
      const head = this.sessionsLoading ? '<div class="loading small ws-sess-loading">대화 목록 불러오는 중…</div>' : ''
      list.innerHTML = head + (rows.map((s, i) => {
        if (!s.id) return `<button type="button" class="ws-sess-row new${i === at ? ' on' : ''}" data-i="${i}"><span class="ws-sess-title">+ 새 대화</span></button>`
        const busy = s.id === this.sid ? this.busy : s.busy
        const when = busy ? '작업 중' : s.updated_at ? ago(new Date(s.updated_at * 1000).toISOString()) : ''
        return `<button type="button" class="ws-sess-row${i === at ? ' on' : ''}${s.id === this.sid ? ' cur' : ''}" data-i="${i}" title="${esc(s.title || s.id)}">
          <span class="ws-sess-dot${busy ? ' busy' : ''}" aria-hidden="true"></span><span class="ws-sess-title">${esc(s.title || s.id)}</span><span class="ws-sess-when${busy ? ' busy' : ''}">${esc(when)}</span></button>`
      }).join('') || '<div class="empty small">맞는 대화가 없습니다</div>')
      list.querySelector('.on')?.scrollIntoView({ block: 'nearest' })
    }
    const pick = (i) => { const s = rows[i]; if (!s) return; closeMenu(); guard(() => this.open(s.id)) }
    list.addEventListener('click', (ev) => { const b = ev.target.closest('[data-i]'); if (b) pick(Number(b.dataset.i)) })
    f.addEventListener('input', () => { at = 0; draw() })
    f.addEventListener('keydown', (ev) => {
      if (ev.isComposing) return
      if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') { ev.preventDefault(); at = (at + (ev.key === 'ArrowDown' ? 1 : -1) + rows.length) % Math.max(rows.length, 1); draw() }
      else if (ev.key === 'Enter') { ev.preventDefault(); pick(at) }
    })
    draw()
    f.focus()
    // 읽어 오는 동안에도 빈 목록 대신 "불러오는 중" 을 보이게 하고, 실패해도 그 표시를 남기지 않는다
    this.refreshSessions().then(draw, draw)
  }

  /* 답 속 경로 열기 (변경, 2026-11-19)
   * 변경 전 정책: 파일·폴더 구분 없이 미리보기(/v1/dev/file)를 불렀다. 폴더는 데몬이 "is a directory" 로 거절해 오류 토스트만 떴다.
   * 변경 후 정책: 폴더면 탐색기 목록에서 그 폴더까지 펼친다(revealDir). 파일은 전처럼 에디터 미리보기.
   *   outside(⌘/Ctrl 클릭)면 앱 밖 — 이 맥의 Finder 에서 본다(/v1/dev/open reveal).
   * 변경 이유: 채팅 폴더 경로 클릭 → 탐색기에서 열기, ⌘클릭은 Finder (사용자 처리메모 10, 2026-11-19). 앱과 웹을 같이 맞춘다.
   * 영향 범위: 채팅 답의 경로 링크. 저장소 없는 대화는 전처럼 Finder. 폴더 판정은 /v1/dev/files 가 파일에서 거절하는 것을 쓴다. */
  async openPath(p, line, outside = false) {
    if (!p) return
    const base = (this.status.cwd || this.root || '').replace(/\/$/, '')
    const abs = p.startsWith('/') ? p : base ? `${base}/${p.replace(/^\.\//, '')}` : null
    if (!abs) throw new ApiError('이 대화에는 작업 폴더가 없어 파일을 열 수 없습니다')
    const clean = abs.replace(/\/$/, '')
    if (outside || !this.root) { await post('/v1/dev/open', { path: clean, reveal: true }); return }
    this.tab = 'files'
    if (!this.sideOpen) { this.sideOpen = true; this.sideUser = true }
    this.layout()
    if (!this.pane('files').querySelector('.ws-preview')) await this.filesStart()
    const listing = await get(`/v1/dev/files?path=${enc(clean)}`).catch(() => null)
    if (listing) { await this.revealDir(clean); return }
    await this.previewPath(clean, line)
  }

  /** 목록에서 그 폴더까지 펼치고 고른 상태로 둔다 (채팅 폴더 링크) */
  async revealDir(abs) {
    const p = this.pane('files')
    const tree = p.querySelector('.ws-tree')
    this.filePath = null
    await this.filesLoad()
    const root = this.root.replace(/\/$/, '')
    let path = root
    for (const name of abs.slice(root.length).split('/').filter(Boolean)) {
      path += `/${name}`
      const row = tree.querySelector(`[data-path="${CSS.escape(path)}"]`)
      if (!row) break
      const kids = row.parentElement.querySelector(':scope > .ws-kids')
      if (!kids || kids.hidden) await this.toggleDir(row)
    }
    tree.querySelector(`[data-path="${CSS.escape(abs)}"]`)?.scrollIntoView({ block: 'nearest' })
    const name = p.querySelector('.ws-file-name')
    name.textContent = abs.split('/').pop()
    name.title = abs
    p.querySelector('.ws-file-acts').innerHTML = `<button class="btn ghost sm" data-ws="file-reveal" data-path="${esc(abs)}" title="Finder 에서 보기">Finder</button>`
    p.querySelector('.ws-editor').hidden = true
    p.querySelector('.ws-img').hidden = true
    const code = p.querySelector('.ws-code')
    code.hidden = false
    code.textContent = '폴더입니다 — 목록에서 펼쳤습니다.'
  }

  // ---- 자동완성 (/ 명령 · @경로) ----

  /* 입력창 자동완성 (새, 2026-11-14)
   * 변경 전 정책: 입력창 안내에 "/ 명령 · @경로" 만 적혀 있었고 후보를 보여 주지 않았다 (명령은 보낸 뒤 데몬이 답했다).
   * 변경 후 정책: 맨 앞이 / 이고 아직 띄어 쓰기 전이면 명령 후보(내장 + 사용자 정의, 설명·인자)를, 캐럿 앞 낱말이 @ 로 시작하면
   *   작업 폴더 기준 그 폴더의 항목(이름 앞부분이 맞는 것 20개, 숨김·.git·node_modules·target·.build 빼고, 폴더는 /)을 입력창 위에
   *   띄운다. ↑↓ 고르기 · Tab·↩ 넣기 · Esc 닫기 · 누르기. 폴더를 넣으면 그 안을 이어서 보인다. 폴더 목록은 10초 동안 다시 읽지 않는다.
   * 변경 이유: 명령·경로를 외우지 않고 고르게 (2026-11-14). xita cli·데스크탑과 같은 규칙.
   * 영향 범위: xita 웹 채팅 입력창. 팝업이 떠 있을 때만 ↩·↑↓·Esc 가 팝업 것이 된다. */
  async updateComplete() {
    const t = this.input
    const v = t.value
    const pos = t.selectionStart
    if (pos !== t.selectionEnd || document.activeElement !== t) return this.closeComplete()
    const before = v.slice(0, pos)
    const cm = before.match(/^\/(\S*)$/)
    if (cm && !/^\S/.test(v.slice(pos))) {
      const q = cm[1].toLowerCase()
      const items = this.cmds.filter((c) => c.name.slice(1).toLowerCase().startsWith(q)).slice(0, 12)
        .map((c) => ({ label: c.name, detail: [c.args, c.about].filter(Boolean).join(' · '), insert: `${c.name} `, start: 0, end: pos }))
      return this.showComplete(items)
    }
    const am = before.match(/(?:^|\s)@(\S*)$/)
    const base = (this.status.cwd || this.root || '').replace(/\/$/, '')
    if (!am || !base) return this.closeComplete()
    const frag = am[1]
    const start = pos - frag.length - 1
    const cut = frag.lastIndexOf('/')
    const dir = cut >= 0 ? frag.slice(0, cut + 1) : ''
    const q = frag.slice(cut + 1).toLowerCase()
    const absDir = (dir.startsWith('/') ? dir : `${base}/${dir}`).replace(/\/+$/, '') || '/'
    const entries = await this.dirEntries(absDir)
    if (t.value !== v || t.selectionStart !== pos) return
    const items = entries
      .filter((e) => !e.name.startsWith('.') && !COMPLETE_SKIP.has(e.name) && e.name.toLowerCase().startsWith(q))
      .slice(0, 20)
      .map((e) => ({ label: `${dir}${e.name}${e.dir ? '/' : ''}`, detail: e.dir ? '폴더' : '', insert: `@${dir}${e.name}${e.dir ? '/' : ' '}`, start, end: pos, dir: !!e.dir }))
    this.showComplete(items)
  }

  async dirEntries(dir) {
    const hit = this.dirCache.get(dir)
    if (hit && Date.now() - hit.at < 10000) return hit.entries
    let entries = []
    try { entries = (await get(`/v1/dev/files?path=${enc(dir)}`)).entries || [] } catch {}
    this.dirCache.set(dir, { at: Date.now(), entries })
    return entries
  }

  showComplete(items) {
    if (!items.length) return this.closeComplete()
    const keep = this.comp && this.comp.items.length === items.length && this.comp.items.every((c, i) => c.label === items[i].label) ? this.comp.at : 0
    this.comp = { items, at: keep }
    this.drawComplete()
    this.el.querySelector('.ws-complete').hidden = false
  }

  drawComplete() {
    const box = this.el.querySelector('.ws-complete')
    box.innerHTML = this.comp.items.map((c, i) => `<div class="ws-comp${i === this.comp.at ? ' on' : ''}" role="option" aria-selected="${i === this.comp.at}" data-comp="${i}"><span class="ws-comp-label">${esc(c.label)}</span>${c.detail ? `<span class="ws-comp-detail">${esc(c.detail)}</span>` : ''}</div>`).join('')
    box.querySelector('.ws-comp.on')?.scrollIntoView({ block: 'nearest' })
  }

  moveComplete(d) {
    const n = this.comp.items.length
    this.comp.at = (this.comp.at + d + n) % n
    this.drawComplete()
  }

  acceptComplete() {
    const c = this.comp?.items[this.comp.at]
    if (!c) return
    this.input.setRangeText(c.insert, c.start, c.end, 'end')
    this.closeComplete()
    this.autosize()
    this.saveDraft()
    if (c.dir) guard(() => this.updateComplete())
  }

  closeComplete() {
    if (!this.comp) return
    this.comp = null
    const box = this.el.querySelector('.ws-complete')
    box.hidden = true
    box.innerHTML = ''
  }

  // ---- 고른 글 인용 ----

  /* 고른 글 인용 (새, 2026-11-14)
   * 변경 전 정책: 답의 일부를 물어보려면 복사해서 입력창에 붙여야 했다.
   * 변경 후 정책: 대화(답·추론·도구 결과·내 말)에서 글을 고르면 그 위에 "입력창에 인용" 단추가 뜨고, 누르면 입력창 끝에
   *   "> " 인용으로 붙인다(4,000자까지). 응답이 흐르는 중에도 그 순간의 글로 붙인다. 스크롤하거나 선택을 풀면 사라진다.
   * 변경 이유: 답의 한 부분을 콕 집어 묻게 (2026-11-14).
   * 영향 범위: xita 웹 채팅 대화 영역의 글 선택. */
  updateQuote() {
    const btn = this.el.querySelector('.ws-quote')
    const sel = getSelection()
    if (!sel || sel.isCollapsed || !sel.rangeCount) return this.hideQuote()
    const r = sel.getRangeAt(0)
    const host = (n) => (n?.nodeType === 1 ? n : n?.parentElement)?.closest?.('.msg')
    const m = host(r.commonAncestorContainer) || host(r.startContainer)
    if (!m || !this.log.contains(m)) return this.hideQuote()
    const text = sel.toString().trim()
    if (!text || text.length > 4000) return this.hideQuote()
    const rect = r.getBoundingClientRect()
    if (!rect.width && !rect.height) return this.hideQuote()
    const wrap = this.el.querySelector('.ws-logwrap').getBoundingClientRect()
    this.quoteText = text
    btn.hidden = false
    btn.style.top = `${Math.max(4, rect.top - wrap.top - 34)}px`
    btn.style.left = `${Math.max(4, Math.min(rect.left - wrap.left, wrap.width - btn.offsetWidth - 4))}px`
  }

  hideQuote() {
    const b = this.el.querySelector('.ws-quote')
    if (b && !b.hidden) b.hidden = true
  }

  useQuote() {
    const text = this.quoteText
    this.hideQuote()
    if (!text) return
    const q = text.split('\n').map((l) => `> ${l}`).join('\n')
    const cur = this.input.value.replace(/\s+$/, '')
    this.input.value = `${cur ? `${cur}\n\n` : ''}${q}\n\n`
    getSelection()?.removeAllRanges()
    this.autosize()
    this.saveDraft()
    this.input.focus()
    this.input.selectionStart = this.input.selectionEnd = this.input.value.length
  }

  // ---- 초안 ----

  /* 초안 보존 (새, 2026-11-14)
   * 변경 전 정책: 입력창 글은 메모리에만 있어 새로고침·탭을 닫으면 사라졌다.
   * 변경 후 정책: 대화마다 이 기기 저장소(xita.chat.draft.<대화 id>)에 쓰던 글을 둔다(0.3초 모아서). 대화를 열 때 입력창이
   *   비어 있으면 되살리고, 보내면 지운다. 첨부·붙여넣기 원문은 두지 않는다.
   * 변경 이유: 쓰던 글을 잃지 않게 (2026-11-14). xita 데스크탑과 같은 규칙.
   * 영향 범위: xita 웹 채팅 입력창 글. */
  saveDraft() {
    const k = this.sid ? `xita.chat.draft.${this.sid}` : null
    clearTimeout(this.draftTimer)
    if (!k) return
    this.draftTimer = setTimeout(() => {
      try { const v = this.input.value; if (v.trim()) localStorage.setItem(k, v); else localStorage.removeItem(k) } catch {}
    }, 300)
  }

  restoreDraft() {
    if (!this.sid || this.input.value.trim()) return
    let v = null
    try { v = localStorage.getItem(`xita.chat.draft.${this.sid}`) } catch {}
    if (v) { this.input.value = v; this.autosize() }
  }

  clearDraft() {
    clearTimeout(this.draftTimer)
    if (!this.sid) return
    try { localStorage.removeItem(`xita.chat.draft.${this.sid}`) } catch {}
  }

  /** 슬래시 명령. 선택지가 오면 고르는 창을, 고르면 `"{command} {value}"` 를 다시 보낸다 */
  async command(line) {
    if (!this.sid) return
    const r = await post(`/v1/sessions/${enc(this.sid)}/command`, { line })
    const res = r.result || {}
    if (res.session_changed && res.session) {
      this.sid = res.session
      this.rememberSid()
      await this.apply(r.view, 'open')
      this.watch()
      await this.refreshSessions()
    } else {
      await this.apply(r.view, false)
    }
    if (res.pick) this.showPick(res.pick)
    else if (res.lines?.length) this.add('notice', res.lines.join('\n'))
    if (res.fill) { this.input.value = res.fill; this.autosize(); this.input.focus() }
    // 사용자 정의 명령·`/go`·`/work`: 친 명령을 남기고 펼친 글을 보낸다
    if (res.submit && !this.busy) {
      this.add('user', line)
      // 일반 보내기(send)와 같이 — 위로 올려 읽는 중이어도 내가 보낸 말은 맨 아래로 내려 보인다
      this.toBottom()
      await this.stream(res.submit, [])
    }
  }

  showPick(pick) {
    const groups = [...new Set(pick.items.map((i) => i.group || ''))]
    const header = (g) => { const d = pick.groups?.find((x) => x.id === g)?.detail || ''; return d ? `${g} · ${d}` : g }
    const rows = (f) => groups.map((g) => {
      const list = pick.items.map((it, n) => ({ it, n })).filter(({ it }) => (it.group || '') === g && (!f || `${it.label} ${it.detail} ${it.group || ''}`.toLowerCase().includes(f)))
      if (!list.length) return ''
      return `${g ? `<div class="nav-label">${esc(header(g))}</div>` : ''}${list.map(({ it, n }) => `
        <div class="list-row link" data-pick="${n}"><span class="dot" style="--c:${it.current ? 'var(--accent)' : 'var(--border-strong)'}"></span>
          <div class="main"><div class="title">${esc(it.label)}</div>${it.detail ? `<div class="meta">${esc(it.detail)}</div>` : ''}</div></div>`).join('')}`
    }).join('') || '<div class="empty">맞는 항목이 없습니다.</div>'
    openModal(`<div class="card-head"><h3>${esc(pick.title)}</h3><button class="btn ghost sm" data-close>닫기</button></div>
      <input type="text" placeholder="거르기" data-pick-filter style="margin-bottom:10px">
      <div class="list modal-list">${rows('')}</div>`)
    const m = $('#modal')
    const filter = m.querySelector('[data-pick-filter]')
    filter.focus()
    filter.addEventListener('input', () => { m.querySelector('.modal-list').innerHTML = rows(filter.value.trim().toLowerCase()) })
    m.querySelector('.modal-list').addEventListener('click', (ev) => {
      const row = ev.target.closest('[data-pick]')
      if (!row) return
      const it = pick.items[Number(row.dataset.pick)]
      closeModal()
      guard(() => this.command(`${pick.command} ${it.value}`))
    })
  }

  /* 도구 실행 확인 카드 (변경)
   * 변경 전 정책: 입력창 위 주황 띠에 '허용 · 이 세션 동안 같은 종류 허용 · 항상 허용 · 거절' 단추 넷을 늘어놓았다. 키보드로는 고를 수 없었고,
   *   누르는 순간 띠를 넘긴 뒤 보내 실패하면 토스트만 떴다. 거절하면서 어떻게 하라고 말할 수 없었고 심각한 작업도 같은 모양이었다.
   * 변경 후 정책: 요청이 있으면 입력창을 숨기고 그 자리에 목록 카드를 띄운다 (쓰던 글은 입력창에 그대로, 카드가 끝나면 입력창으로 포커스).
   *   머리 '{도구} 실행을 허용할까요?' + 대기 수, 요약은 고정폭 블록(최대 높이·스크롤·선택·복사), 번호 고정 선택지
   *   1 예, 이번만 · 2 예, 이 세션 동안 같은 종류는 묻지 않기 · 3 예, 앞으로 항상 묻지 않기 · 4 아니요 · 5 아니요, 다르게 하라고 말하기.
   *   ↑↓ 고르기(고른 줄 강조) · ↩ 확정 · 숫자 1–5 바로 · Esc 는 4 · 클릭. 키는 document 에서 먼저 받아 입력창에 포커스가 있어도 카드가
   *   우선이다 (카드 밖 다른 입력칸·모달·한글 조합 중·⌘⌃⌥ 조합은 건드리지 않는다). 5번은 카드 안 한 줄 칸에 적어 ↩ 로 거절 + 메모
   *   (빈 칸이면 그냥 거절 — 이 칸에서는 ↩ 가 보내기), Esc 로 목록으로. 심각한 작업(요약이 '⚠ 다시 확인' 으로 시작)은 주황 경고 톤·
   *   '다시 확인' 표시·판정 이유와 왜 줄을 위에 두고 3번을 숨긴다(번호는 1·2·4·5 그대로).
   *   답이 데몬에 닿은 뒤 카드를 넘기고 고른 것에 맞는 안내 줄(5번이면 메모 앞 60자)을 남긴다. 못 보내면 카드를 두고 카드에 오류를 보인다.
   * 변경 이유: 도구 허용을 목록 카드로 표시 (2026-11-13). xita cli·데스크톱 앱과 같은 번호·문구.
   * 영향 범위: xita 웹 제품 채팅의 도구 실행 확인(ask 모드·심각한 작업 재확인). 소유자 승인 카드(.ws-owner)는 그대로. */
  /* 승인 범위·질문 카드 순서 (변경, 2026-11-14)
   * 변경 전 정책: 2·3번은 "같은 종류" 라고만 적혔다. 카드는 확인 카드 하나뿐이었다.
   * 변경 후 정책: 요청에 `scope` 가 있으면 2·3번 뒤에 " · {범위}" (백틱은 코드 모양). 질문 카드(ask_user)와 함께 있으면
   *   먼저 온 것부터 보인다 — 질문이 앞이면 확인 카드는 숨는다(키도 받지 않는다).
   * 변경 이유: 무엇을 허용하는지 보고 고르게, 질문과 확인이 섞여도 순서대로 — 소유자 2026-11-14 결정.
   * 영향 범위: 확인 카드 글자와 보이는 차례. 허용 규칙·번호·키는 그대로. */
  renderApproval() {
    // 질문 카드를 먼저 맞춘다 (질문이 앞이면 확인 카드는 숨는다)
    this.renderQuestion()
    const box = this.el.querySelector('.ws-approval')
    const form = this.el.querySelector('.ws-input')
    const a = this.frontApproval()
    const q = this.frontQuestion()
    // 확인·질문 카드가 떠 있는 동안은 진행 줄을 숨기고, 탭 제목은 '승인 대기'·'질문 대기' (setBusy 주석)
    const row = this.log.querySelector('.ws-busy')
    if (row) row.hidden = !!(a || q)
    if (this.busy) chatTitle.set(this, a ? 'approval' : q ? 'question' : 'busy')
    const focused = box.contains(document.activeElement)
    if (!a) {
      this.apFor = null
      this.apKey = ''
      if (box.hidden) return
      box.hidden = true
      box.innerHTML = ''
      if (q) return
      form.hidden = false
      this.autosize()
      // 카드가 키를 받고 있었으면(또는 포커스가 갈 곳을 잃었으면) 입력창으로 돌려준다
      if (focused || !document.activeElement || document.activeElement === document.body) this.input.focus()
      return
    }
    if (this.apFor !== a.id) { this.apFor = a.id; this.apPick = approvalNewHost(a.summary) ? 3 : 1; this.apNote = null }
    const severe = approvalSevere(a.summary)
    const flag = severe ? '다시 확인' : approvalNewHost(a.summary) ? '처음 보는 주소' : ''
    const more = this.approvals.length - 1
    const err = this.apErr?.id === a.id ? this.apErr.message : ''
    const noting = this.apNote != null
    const appearing = box.hidden
    box.hidden = false
    form.hidden = true
    // 같은 모양이면 다시 그리지 않는다 (상태 줄을 그릴 때마다 불려 메모 칸 글·포커스가 흔들리지 않게)
    const key = [a.id, more, this.apPick, noting, err, this.apSending].join('\u0001')
    if (key === this.apKey) return
    this.apKey = key
    const wasNoting = !!box.querySelector('.ap-note')
    const { head, body } = approvalSplit(a.summary)
    const hint = this.apSending ? '보내는 중…'
      : noting ? '↩ 보내기 (빈 칸이면 그냥 거절) · Esc 목록으로'
        : severe ? '↑↓ 고르기 · ↩ 확정 · 1·2·4·5 · Esc 거절' : '↑↓ 고르기 · ↩ 확정 · 1–5 · Esc 거절'
    box.classList.toggle('severe', !!flag)
    box.innerHTML = `<div class="ap-head">${flag ? '<span class="ap-warn" aria-hidden="true">⚠</span>' : icon('check', 'ap-icon')}
        <span class="ap-title">${esc(a.name)} 실행을 허용할까요?</span>${flag ? `<span class="ap-flag">${flag}</span>` : ''}
        <span class="spacer"></span>${more > 0 ? `<span class="ap-more">+${more} 대기</span>` : ''}</div>
      ${head.map((l, i) => `<div class="ap-why${i === 0 ? ' first' : ''}">${esc(l)}</div>`).join('')}
      ${body ? `<pre class="ap-body">${esc(body)}</pre>` : ''}
      <div class="ap-list" role="listbox" aria-label="고르기">${approvalChoices(a.summary).map(([n, label]) => `
        <button type="button" class="ap-opt${n === this.apPick ? ' on' : ''}" role="option" aria-selected="${n === this.apPick}" data-ap-pick="${n}" tabindex="-1"${this.apSending ? ' disabled' : ''}>
          <span class="ap-caret" aria-hidden="true">›</span><span class="ap-num">${n}</span><span>${esc(label)}${(n === 2 || n === 3) && a.scope ? `<span class="ap-scope"> · ${codeSpans(a.scope)}</span>` : ''}</span></button>${n === 5 && noting
          ? '<input class="ap-note" type="text" placeholder="어떻게 다르게 할지 적어 주세요" aria-label="어떻게 다르게 할지" autocomplete="off">' : ''}`).join('')}</div>
      ${err ? `<div class="ap-err">${esc(err)}</div>` : ''}
      <div class="ap-hint">${hint}</div>`
    const note = box.querySelector('.ap-note')
    if (note) {
      note.value = this.apNote
      if (focused || appearing || !wasNoting) { note.focus(); note.selectionStart = note.selectionEnd = note.value.length }
    } else if (focused || appearing) {
      box.focus({ preventScroll: true })
    }
  }

  /** 확인 카드·질문 카드 중 먼저 온 것 (도착 순번) */
  frontApproval() {
    const a = this.approvals[0]
    const q = this.questions[0]
    return a && (!q || a.seq < q.seq) ? a : null
  }

  frontQuestion() {
    const a = this.approvals[0]
    const q = this.questions[0]
    return q && (!a || q.seq < a.seq) ? q : null
  }

  /** 확인 카드 키 (renderApproval 주석 참고). document capture 단계라 입력창의 keydown 보다 먼저 온다 */
  approvalKey(ev) {
    const box = this.el.querySelector('.ws-approval')
    if (!this.approvals.length || box.hidden || !this.el.isConnected) return
    if (ev.isComposing || ev.keyCode === 229 || ev.metaKey || ev.ctrlKey || ev.altKey) return
    // 고르기 창 같은 모달이 떠 있으면 그쪽 키
    if (document.getElementById('modal')) return
    const t = ev.target
    const editable = t instanceof HTMLElement && (t.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName))
    // 카드 밖의 다른 입력칸(터미널·사이드바 등)은 건드리지 않는다. 채팅 입력창은 카드가 앞선다
    if (editable && t !== this.input && !box.contains(t)) return
    const stop = () => { ev.preventDefault(); ev.stopPropagation() }
    const note = box.querySelector('.ap-note')
    if (note) {
      // 5번 메모 칸: ↩ 는 보내기(빈 칸이면 그냥 거절), Esc 는 목록으로, 다른 키는 칸에 적는다
      if (ev.key === 'Enter') { stop(); this.answer('deny', note.value) }
      else if (ev.key === 'Escape') { stop(); this.apNote = null; this.renderApproval() }
      else if (t !== note) note.focus()
      return
    }
    const nums = approvalChoices(this.approvals[0].summary).map(([n]) => n)
    const at = Math.max(nums.indexOf(this.apPick), 0)
    let pick = null
    if (ev.key === 'ArrowUp') this.apPick = nums[(at + nums.length - 1) % nums.length]
    else if (ev.key === 'ArrowDown') this.apPick = nums[(at + 1) % nums.length]
    else if (ev.key === 'Enter') pick = nums[at]
    else if (ev.key === 'Escape') pick = 4
    else if (/^[1-5]$/.test(ev.key)) pick = Number(ev.key)
    else return
    stop()
    if (this.apSending) return
    if (pick == null) this.renderApproval()
    else this.approvalChoose(pick)
  }

  /** 목록 번호 하나를 고른다 — 5번은 메모 칸을 연다. 숨긴 번호(심각한 작업의 3번)는 받지 않는다 */
  approvalChoose(n) {
    const a = this.approvals[0]
    if (!a || this.apSending) return
    const c = approvalChoices(a.summary).find(([k]) => k === n)
    if (!c) return
    this.apPick = n
    if (n === 5) {
      if (this.apNote == null) this.apNote = ''
      this.renderApproval()
      return
    }
    this.answer(c[2])
  }

  /** 맨 앞 확인 요청에 답한다. deny 의 note 는 '다르게 하라는 말' (한 줄로, 비면 싣지 않는다) */
  async answer(decision, note) {
    const a = this.approvals[0]
    if (!a || this.apSending) return
    const memo = decision === 'deny' ? String(note ?? '').replace(/\s*\n\s*/g, ' ').trim() : ''
    const body = { id: a.id, decision }
    if (memo) body.note = memo
    this.apSending = true
    this.apErr = null
    this.renderApproval()
    try {
      const r = await post(`/v1/sessions/${enc(this.sid)}/approve`, body)
      this.approvals = this.approvals.filter((x) => x.id !== a.id)
      this.add('notice', `? ${a.name} · ${r?.answered === false ? '이미 끝난 요청이라 답이 반영되지 않았습니다' : approvalMark(decision, memo)}`)
    } catch (e) {
      this.apErr = { id: a.id, message: `답을 보내지 못했습니다 — ${e?.message || e}` }
    } finally {
      this.apSending = false
      this.renderApproval()
    }
  }

  // ---- 질문 카드 (ask_user) ----

  /* 에이전트의 질문 카드 (새, 2026-11-14)
   * 변경 전 정책: 에이전트가 물으려면 글로 묻고 턴을 끝냈다. 고를 수 있는 질문 화면이 없었다.
   * 변경 후 정책: `tool/call` 의 `ask_user`(인자 = 질문들)를 보면 그 호출 id 로 입력창 자리에 카드를 띄운다 (쓰던 글은 그대로).
   *   머리 "질문 i/n" + header 칩, 질문 글, 선택지 번호 1..k(이름 굵게·설명 옅게) 와 k+1 "직접 입력". 여러 개 고르기면 켜고 끄기.
   *   ↑↓ 고르기(끝에서 반대쪽으로) · ↩ 확정 · 숫자 바로 · Space 켜고 끄기(여러 개) · ← 이전 질문 · Esc 답하지 않기.
   *   직접 입력 칸에서는 ↩ 확정, 빈 칸 ↩·Esc 는 목록으로. 마지막 질문을 확정하면 `POST /answer` 로 보내고 대화에 "? 질문 · …" 을 남긴다.
   *   못 보내면 카드를 두고 오류를 보인다. 같은 id 의 `tool/result` 가 오거나 턴이 끝나면 닫는다. 확인 카드와는 먼저 온 것부터.
   * 변경 이유: 대화형 질문 카드 지원 (2026-11-14). xita cli·데스크탑과 같은 키·문구.
   * 영향 범위: xita 웹 채팅에서 에이전트가 질문할 때만. */
  addQuestion(id, raw) {
    const qs = parseAsk(raw)
    if (!id || !qs || this.questions.some((q) => q.id === id)) return
    this.questions.push({ id, qs, seq: ++this.cardSeq, i: 0, pick: 0, sel: new Set(), typing: null, answers: [], err: '', sending: false })
    this.renderApproval()
    if (!this.watching) this.notify('질문에 답해 주세요')
  }

  dropQuestion(id) {
    const n = this.questions.length
    this.questions = this.questions.filter((q) => q.id !== id)
    if (this.questions.length !== n) this.renderApproval()
  }

  renderQuestion() {
    const box = this.el.querySelector('.ws-qcard')
    const form = this.el.querySelector('.ws-input')
    const q = this.frontQuestion()
    const focused = box.contains(document.activeElement)
    if (!q) {
      this.qKey = ''
      if (box.hidden) return
      box.hidden = true
      box.innerHTML = ''
      if (this.frontApproval()) return
      form.hidden = false
      this.autosize()
      if (focused || !document.activeElement || document.activeElement === document.body) this.input.focus()
      return
    }
    const appearing = box.hidden
    box.hidden = false
    form.hidden = true
    const cur = q.qs[q.i]
    const k = cur.options.length
    const more = this.approvals.length + this.questions.length - 1
    // 같은 모양이면 다시 그리지 않는다 (직접 입력 칸의 글·포커스가 흔들리지 않게)
    const key = [q.id, q.i, q.pick, [...q.sel].join(','), q.typing != null, q.err, q.sending, more].join('\u0001')
    if (key === this.qKey) return
    this.qKey = key
    const wasTyping = !!box.querySelector('.q-type')
    const hint = q.sending ? '보내는 중…'
      : q.typing != null ? '↩ 확정 · Esc 목록으로'
        : cur.multi ? '↑↓ 고르기 · Space 켜고 끄기 · ↩ 확정 · 숫자 · Esc 답하지 않기' : '↑↓ 고르기 · ↩ 확정 · 숫자 · Esc 답하지 않기'
    /* 질문 선택지 글자 드래그 복사 (변경, 2026-11-25)
     * 변경 전 정책: 선택지 줄이 <button> 이었다. 브라우저는 단추 안 글의 마우스 선택을 막아 이름·설명을 끌어 복사할 수 없었다 (질문 글·머리는 가능).
     * 변경 후 정책: 줄을 단추가 아닌 div(role="option") 로 그린다 — 글을 끌어 고를 수 있고 그냥 누르면 전처럼 고른다.
     *   카드 안 글을 끌어 고른 채 놓은 클릭은 선택지로 보지 않는다(qClick). 보내는 중은 disabled 대신 aria-disabled 로 표시한다.
     * 변경 이유: 소유자 2026-11-25 "질문창에 표시되는 것들도 드래그 복사 가능 하도록". 앱 QuestionCard 도 같은 변경.
     * 영향 범위: xita 웹 질문 카드의 선택지 줄만. 확인 카드(.ws-approval) 줄은 그대로 단추다. */
    const opt = (j, inner) => `<div class="ap-opt${j === q.pick ? ' on' : ''}" role="option" aria-selected="${j === q.pick}" data-q-pick="${j}" tabindex="-1"${q.sending ? ' aria-disabled="true"' : ''}>
        <span class="ap-caret" aria-hidden="true">›</span><span class="ap-num">${j + 1}</span>${inner}</div>`
    const check = (j) => (cur.multi ? `<span class="q-check${q.sel.has(j) ? ' on' : ''}" aria-hidden="true">${q.sel.has(j) ? '✓' : ''}</span>` : '')
    // 추천 배지: recommended 표시가 있는 선택지, 없으면 첫 선택지(관례) — 항상 하나는 추천을 보인다
    const recAt = Math.max(0, cur.options.findIndex((o) => o.recommended))
    box.innerHTML = `<div class="ap-head">${icon('spark', 'ap-icon')}<span class="ap-title">질문${q.qs.length > 1 ? ` ${q.i + 1}/${q.qs.length}` : ''}</span>
        ${cur.header ? `<span class="q-chip">${esc(cur.header)}</span>` : ''}<span class="spacer"></span>${more > 0 ? `<span class="ap-more">+${more} 대기</span>` : ''}</div>
      <div class="q-text">${esc(cur.question)}</div>
      <div class="ap-list" role="listbox" aria-label="고르기"${cur.multi ? ' aria-multiselectable="true"' : ''}>${cur.options.map((o, j) => opt(j,
        `${check(j)}<span class="q-opt"><strong>${esc(o.label)}</strong>${j === recAt ? '<span class="q-rec">추천</span>' : ''}${o.description ? `<span class="q-desc">${esc(o.description)}</span>` : ''}</span>`)).join('')}
        ${opt(k, '<span class="q-opt">직접 입력</span>')}${q.typing != null ? '<input class="q-type" type="text" placeholder="답을 적어 주세요" aria-label="직접 입력" autocomplete="off">' : ''}</div>
      ${q.err ? `<div class="ap-err">${esc(q.err)}</div>` : ''}
      <div class="q-foot"><div class="ap-hint">${hint}</div>${this.qButtons(q)}</div>`
    const input = box.querySelector('.q-type')
    if (input) {
      input.value = q.typing
      if (focused || appearing || !wasTyping) { input.focus(); input.selectionStart = input.selectionEnd = input.value.length }
    } else if (focused || appearing) {
      box.focus({ preventScroll: true })
    }
  }

  /* 질문 카드 단추 (새, 2026-12-19)
   * 변경 전 정책: 여러 개 고르기 확정·직접 입력 확정은 ↩, 답하지 않기는 Esc, 이전 질문은 ← 로만 됐다. 줄을 누르면 하나 고르기만 바로 확정됐다.
   * 변경 후 정책: 카드 아래에 단추를 둔다 — 보통은 [이전](두 번째 질문부터)·[답하지 않기]·[확정](고른 줄로, 여러 개 고르기는
   *   하나 이상 켰을 때만), 직접 입력 중엔 [목록으로]·[확정](빈 칸이면 칸으로 돌아간다). 키는 전과 같다.
   * 변경 이유: 폰 웹은 키보드가 없어 여러 개 고르기·직접 입력 질문을 확정할 수 없었다 (소유자 2026-12-19).
   * 영향 범위: xita 웹 질문 카드 아래 단추 줄. 답 형식·보내는 곳은 그대로. 앱 QuestionCard 도 같게 바꿨다. */
  qButtons(q) {
    const cur = q.qs[q.i]
    const off = q.sending ? ' disabled' : ''
    const b = (act, label, cls = 'ghost', dis = '') => `<button type="button" class="btn sm ${cls}" data-q-act="${act}"${off || dis}>${label}</button>`
    if (q.typing != null) return `<div class="q-acts">${b('list', '목록으로')}${b('ok', '확정', 'primary')}</div>`
    const okOff = cur.multi && !q.sel.size ? ' disabled' : ''
    return `<div class="q-acts">${q.i > 0 ? b('back', '이전') : ''}${b('dismiss', '답하지 않기')}${b('ok', '확정', 'primary', okOff)}</div>`
  }

  /** 질문 카드 단추 누름 (qButtons 주석) */
  qAct(q, act) {
    if (q.sending) return
    if (act === 'back' && q.i > 0) this.qBack(q)
    else if (act === 'dismiss') this.qSend(q, null)
    else if (act === 'list') { q.typing = null; this.renderApproval() }
    else if (act === 'ok' && q.typing != null) {
      const input = this.el.querySelector('.ws-qcard .q-type')
      const text = (input?.value ?? q.typing).trim()
      if (text) this.qConfirm(q, { selected: [], text })
      else input?.focus()
    } else if (act === 'ok') this.qChoose(q, q.pick)
  }

  /** 질문 카드 키 (renderQuestion 주석). 확인 카드처럼 document capture 단계에서 입력창보다 먼저 받는다 */
  questionKey(ev) {
    const box = this.el.querySelector('.ws-qcard')
    const q = this.frontQuestion()
    if (!q || box.hidden || !this.el.isConnected) return
    if (ev.isComposing || ev.keyCode === 229 || ev.metaKey || ev.ctrlKey || ev.altKey) return
    if (document.getElementById('modal')) return
    const t = ev.target
    const editable = t instanceof HTMLElement && (t.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName))
    if (editable && t !== this.input && !box.contains(t)) return
    const stop = () => { ev.preventDefault(); ev.stopPropagation() }
    const cur = q.qs[q.i]
    const k = cur.options.length
    if (q.typing != null) {
      const input = box.querySelector('.q-type')
      if (ev.key === 'Enter') {
        stop()
        const text = (input?.value ?? q.typing).trim()
        if (text) this.qConfirm(q, { selected: [], text })
        else { q.typing = null; this.renderApproval() }
      } else if (ev.key === 'Escape') { stop(); q.typing = null; this.renderApproval() }
      else if (input && t !== input) input.focus()
      return
    }
    if (q.sending) {
      if (['ArrowUp', 'ArrowDown', 'ArrowLeft', 'Enter', 'Escape', ' '].includes(ev.key) || /^[1-9]$/.test(ev.key)) stop()
      return
    }
    if (ev.key === 'ArrowUp') { stop(); q.pick = (q.pick + k) % (k + 1); this.renderApproval() }
    else if (ev.key === 'ArrowDown') { stop(); q.pick = (q.pick + 1) % (k + 1); this.renderApproval() }
    else if (ev.key === 'ArrowLeft' && q.i > 0) { stop(); this.qBack(q) }
    else if (ev.key === 'Escape') { stop(); this.qSend(q, null) }
    else if (ev.key === ' ' && cur.multi && q.pick < k) { stop(); this.qToggle(q, q.pick) }
    else if (ev.key === 'Enter') { stop(); this.qChoose(q, q.pick) }
    else if (/^[1-9]$/.test(ev.key) && Number(ev.key) <= k + 1) { stop(); this.qClick(q, Number(ev.key) - 1) }
  }

  /** 번호를 누르거나 줄을 누름: 여러 개 고르기면 켜고 끄기, 아니면 고르고 확정 (k 는 직접 입력) */
  qClick(q, j) {
    if (q.sending) return
    // 카드 안 글을 끌어 고른 채 놓으면 선택지를 고른 것으로 보지 않는다 (드래그 복사) — 고른 글이 남아 있으면 무시
    const sel = window.getSelection()
    if (sel && !sel.isCollapsed && this.el.querySelector('.ws-qcard')?.contains(sel.anchorNode)) return
    q.pick = j
    if (q.qs[q.i].multi && j < q.qs[q.i].options.length) this.qToggle(q, j)
    else this.qChoose(q, j)
  }

  qToggle(q, j) {
    if (q.sel.has(j)) q.sel.delete(j)
    else q.sel.add(j)
    this.renderApproval()
  }

  /** ↩: 직접 입력이면 칸을 열고, 여러 개 고르기는 하나라도 켰을 때 확정, 아니면 그 선택지로 확정 */
  qChoose(q, j) {
    const cur = q.qs[q.i]
    if (j === cur.options.length) { q.typing = ''; this.renderApproval(); return }
    if (cur.multi) {
      if (!q.sel.size) return
      this.qConfirm(q, { selected: [...q.sel].sort((a, b) => a - b).map((x) => cur.options[x].label) })
      return
    }
    this.qConfirm(q, { selected: [cur.options[j].label] })
  }

  /** 이 질문의 답을 정하고 다음 질문으로, 마지막이면 보낸다 */
  qConfirm(q, ans) {
    q.answers[q.i] = ans
    if (q.i + 1 < q.qs.length) {
      q.i += 1
      q.pick = 0
      q.sel = new Set()
      q.typing = null
      this.renderApproval()
      return
    }
    this.qSend(q, q.answers)
  }

  /** ←: 이전 질문으로 (그때 고른 것을 되살린다) */
  qBack(q) {
    q.i -= 1
    const prev = q.answers[q.i] || { selected: [] }
    q.answers.length = q.i
    const opts = q.qs[q.i].options
    const idx = (prev.selected || []).map((l) => opts.findIndex((o) => o.label === l)).filter((x) => x >= 0)
    q.sel = q.qs[q.i].multi ? new Set(idx) : new Set()
    q.pick = idx[0] ?? (prev.text ? opts.length : 0)
    q.typing = null
    this.renderApproval()
  }

  /** 답(질문마다 {selected, text}) 또는 닫기(null)를 보낸다 */
  async qSend(q, answers) {
    if (q.sending) return
    q.sending = true
    q.err = ''
    this.renderApproval()
    try {
      const r = await post(`/v1/sessions/${enc(this.sid)}/answer`, answers ? { id: q.id, answers } : { id: q.id, dismiss: true })
      this.questions = this.questions.filter((x) => x !== q)
      const line = r?.answered === false ? '이미 끝난 질문이라 답이 반영되지 않았습니다' : answers ? askSummary(answers) : '답하지 않음'
      this.add('notice', `? 질문 · ${line}`)
    } catch (e) {
      q.err = `답을 보내지 못했습니다 — ${e?.message || e}`
    } finally {
      q.sending = false
      this.renderApproval()
    }
  }

  /** 그림은 모델에 그대로 보낼 base64 로, 그 밖의 파일은 데몬에 올려 작업 폴더 경로로 */
  async attach(file) {
    const data = await new Promise((ok, fail) => {
      const r = new FileReader()
      r.onload = () => { const url = String(r.result); ok(url.slice(url.indexOf(',') + 1)) }
      r.onerror = () => fail(new Error(`${file.name} 을 읽지 못했습니다`))
      r.readAsDataURL(file)
    })
    if (['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(file.type)) {
      this.images.push({ media_type: file.type, data })
      this.renderAttach()
      return
    }
    if (!this.sid) throw new ApiError('대화가 열린 뒤에 붙일 수 있습니다')
    if (file.size > 20 * 1024 * 1024) throw new ApiError(`${file.name}: 파일은 20MB 까지 붙일 수 있습니다`)
    const r = await post(`/v1/sessions/${enc(this.sid)}/attach`, { name: file.name || 'file', data })
    this.files.push({ name: r.name, path: r.path, size: r.size })
    this.renderAttach()
  }

  renderAttach() {
    const box = this.el.querySelector('.ws-attach')
    box.hidden = !this.images.length && !this.files.length
    box.innerHTML = this.images.map((im, n) => `<button type="button" class="ws-thumb" data-unattach="${n}" title="빼기"><img alt="" src="data:${esc(im.media_type)};base64,${im.data}"><span>×</span></button>`).join('')
      + this.files.map((f, n) => `<button type="button" class="ws-file" data-unfile="${n}" title="${esc(f.path)} · 빼기">${icon('file', '')}<span class="ellipsis">${esc(f.name)}</span><span class="muted">${esc(fileSize(f.size))}</span><b>×</b></button>`).join('')
    this.updateSend()
  }

  // ---- 승인 요청 (에이전트가 남긴 출시·배포 등, 이 제품 것) ----

  /* 채팅 안 승인 카드 (새)
   * 변경 전 정책: 에이전트가 남긴 승인 요청(출시·출시 완료·배포)은 왼쪽 '승인' 화면에서만 처리했고, 에이전트는 "xita 데스크탑에서 기다린다"고 안내했다.
   * 변경 후 정책: 이 제품의 기다리는 승인 요청을 채팅 입력창 위에 카드로 보이고, 거절·승인하고 실행을 바로 누른다(승인 화면과 같은 동작).
   *   도구가 승인 요청을 남기면 바로, 턴이 끝날 때마다 다시 읽는다.
   * 변경 이유: 채팅으로 배포를 시키고 같은 자리에서 승인하게 (소유자 요청 2026-11-03).
   * 영향 범위: xita 웹 제품 채팅. 승인 데이터와 실행은 `/v1/approvals` 그대로. */
  refreshOwner() {
    const before = state.approvals?.pending?.length
    return loadApprovals().then(() => this.followJobs()).then(() => {
      this.renderOwner()
      if (state.approvals?.pending?.length !== before) renderNav(route())
    }).catch(() => {})
  }

  /* 채팅 화면이 떠 있는 동안 승인 따라가기 (새)
   * 변경 전 정책: 채팅 안 승인 카드는 화면을 열 때, 이 채팅의 도구가 승인을 남길 때, 턴이 끝날 때만 다시 읽었다.
   *   다른 곳(다른 대화·작업 터미널·xita 데스크탑)에서 생긴 요청은 화면을 다시 열어야 보였고, 승인한 배포의 진행은 채팅에 안 보였다.
   * 변경 후 정책: 이 제품 채팅이 화면에 떠 있고 탭이 보이는 동안 4초마다 승인 요청을 다시 읽는다.
   *   승인한 배포(running)는 카드로 남아 마지막 배포 로그 줄을 보이고, 끝나면(applied·failed) 채팅에 결과 한 줄을 남긴다.
   * 변경 이유: 채팅 화면이 떠 있을 때 승인 요청과 배포 진행이 실시간으로 보여야 한다 (소유자 요청 2026-11-03).
   * 영향 범위: xita 웹 제품 채팅만. 다른 메뉴로 가거나 탭이 숨으면 읽지 않는다. 데몬 API 는 그대로. */
  watchOwner() {
    if (this.ownerTimer) return
    this.ownerTimer = setInterval(() => {
      if (!this.el.isConnected) { clearInterval(this.ownerTimer); this.ownerTimer = null; return }
      if (document.hidden) return
      this.refreshOwner()
    }, 4000)
  }

  /** 이 제품의 진행 중 배포 로그를 읽고, 진행 중이던 요청이 끝났으면 채팅에 남긴다 */
  async followJobs() {
    const all = [...(state.approvals?.pending || []), ...(state.approvals?.recent || [])].filter((a) => a.product === this.id)
    this.jobs ??= new Map()
    for (const a of all) {
      if (a.status === 'running') {
        const j = a.job ? await get(`/v1/deploy/jobs/${enc(a.job)}`).then((r) => r.job).catch(() => null) : null
        this.jobs.set(a.id, j)
      } else if (this.jobs.has(a.id)) {
        this.jobs.delete(a.id)
        const ok = a.status === 'applied'
        const line = `${ok ? '끝남' : '실패'} · ${a.title || ACTION_LABEL[a.action] || a.id}${a.result ? ` — ${a.result}` : ''}`
        this.add(ok ? 'notice' : 'error', line)
        toast(line, ok ? 'ok' : 'error')
      }
    }
  }

  renderOwner() {
    const box = this.el.querySelector('.ws-owner')
    const mine = (a) => a.product === this.id
    const list = (state.approvals?.pending || []).filter(mine)
    const running = (state.approvals?.recent || []).filter((a) => mine(a) && a.status === 'running')
    box.hidden = !list.length && !running.length
    // 4초마다 다시 그리므로 바뀐 게 없으면 그대로 둔다 (열어 둔 '자세히' 가 닫히지 않게)
    const html = running.map((a) => {
      const j = this.jobs?.get(a.id)
      const last = (j?.log || []).slice(-1)[0] || '시작하는 중…'
      return `<div class="ws-owner-row running">
      <div class="main"><div class="title ellipsis">실행 중 · ${esc(a.title || ACTION_LABEL[a.action] || a.id)}</div>
        <div class="small muted ellipsis">${esc(last)}</div></div>
      ${a.action === 'deploy' || a.action === 'store.listing' ? `<a class="btn sm" href="#/p/${enc(this.id)}/${a.action === 'deploy' ? 'deploy' : 'listing'}">로그</a>` : ''}
    </div>`
    }).join('') + list.map((a) => `<div class="ws-owner-row">
      <div class="main"><div class="title ellipsis">승인 요청 · ${esc(a.title || ACTION_LABEL[a.action] || a.id)}</div>
        ${a.detail ? `<details class="small"><summary class="muted">자세히</summary><div class="ws-owner-detail">${esc(a.detail)}</div></details>` : ''}</div>
      <button type="button" class="btn danger sm" data-act="approval-reject" data-id="${esc(a.id)}">거절</button>
      <button type="button" class="btn primary sm" data-act="approval-approve" data-id="${esc(a.id)}" data-action="${esc(a.action)}" data-track="${esc(a.params?.track || '')}">승인하고 실행</button>
    </div>`).join('')
    if (html !== this.ownerHtml) { this.ownerHtml = html; box.innerHTML = html }
  }

  /* 브랜치 고르기 (새)
   * 변경 전 정책: 상태 줄 브랜치는 이름만 보였다.
   * 변경 후 정책: 누르면 그 폴더 저장소의 로컬 브랜치 목록. 지금 브랜치는 ✓ 와 강조색, 다른 브랜치를 누르면 git switch 한다.
   *   git 이 거절하면 (커밋 안 한 변경이 덮이는 경우 등) 그 출력을 알림으로 보이고 브랜치는 그대로다.
   * 변경 이유: 상태 줄에서 브랜치를 보고 바로 바꾸게 (소유자 2026-11-04).
   * 영향 범위: 이 채팅 폴더 저장소의 HEAD·작업 트리. 응답 중에는 바꾸지 않는다. */
  async branchMenu(el) {
    const repo = this.status.cwd
    // 목록을 받는 중에 또 누르면 무시한다 (두 번 열리지 않게)
    if (!repo || this.branchLoading) return
    this.branchLoading = true
    let r
    try { r = await get(`/v1/dev/git/branches?repo=${enc(repo)}`) } finally { this.branchLoading = false }
    const list = r.branches || []
    showMenu(el, list.length ? [
      { hint: this.busy ? '응답 중에는 브랜치를 바꾸지 않습니다' : '브랜치 바꾸기' },
      ...list.map((b) => b === r.current
        ? { label: `✓ ${b}`, cls: 'current', run: () => {} }
        : { label: `\u2003${b}`, run: () => this.switchBranch(repo, b) }),
    ] : [{ hint: `로컬 브랜치가 없습니다${r.current ? ` (지금 ${r.current})` : ''}` }])
  }

  async switchBranch(repo, branch) {
    if (this.busy) throw new ApiError('응답이 끝난 뒤 바꾸세요')
    const r = await post('/v1/dev/git/switch', { repo, branch })
    if (!r.ok) throw new ApiError(`브랜치를 바꾸지 못했습니다 — ${clip((r.output || '').trim(), 200)}`)
    this.status.branch = branch
    this.renderHead()
    if (this.pane('git').querySelector('.ws-repo')?.value) guard(() => this.gitLoad())
    toast(`${branch} 브랜치로 바꿨습니다`, 'ok')
  }

  /** 경로를 누르면 전체 경로 상자, 상자를 누르면 복사 */
  cwdPopover(el) {
    const cwd = this.status.cwd
    if (!cwd) return
    const m = showPopover(el, `<button type="button" class="ws-path" title="${esc(cwd)}"><code>${esc(cwd)}</code><span class="small muted">눌러서 복사</span></button>`)
    m.querySelector('.ws-path').onclick = async () => {
      closeMenu()
      if (await copyText(cwd)) toast('경로를 복사했습니다', 'ok'); else prompt('경로를 복사하세요', cwd)
    }
  }

  /** 메트릭 상자: 마지막(또는 지금) 턴 + 컨텍스트 + 모델 */
  metricsHtml() {
    const s = this.status
    const pct = s.ctx_window ? Math.floor((s.ctx_used * 100) / s.ctx_window) : null
    const rows = turnRows(this.turn)
    const ctx = pct != null ? [['컨텍스트', `${pct}% · ${commas(s.ctx_used)} / ${commas(s.ctx_window)}`]] : []
    const model = [['모델', s.provider ? `${s.provider} › ${s.model}` : '없음'], ['API', s.api || '-'], ['추론 강도', s.effort || 'default']]
    const table = (r) => r.map(([k, v]) => `<div class="mrow"><span class="muted">${esc(k)}</span><span class="num">${esc(String(v))}</span></div>`).join('')
    return `<div class="metrics">
      <div class="mhead">${this.turn ? (this.turn.ended == null ? '지금 턴' : '마지막 턴') : '아직 턴이 없습니다'}</div>${table(rows)}
      ${ctx.length ? `<div class="sep"></div>${table(ctx)}` : ''}<div class="sep"></div>${table(model)}</div>`
  }

  /* 글칸 높이 (재변경)
   * 변경 전 정책: 기본 3줄(rows=3)이고 배치 결과를 그대로 써 최대 200px 까지 컸다 — 첫 입력에도 높이가 흔들렸다.
   * 변경 후 정책: 기본 한 줄. 개행하면 위로 자라고(줄 간격 포함 실제 한 줄 높이씩) 8줄 위로는 스크롤한다.
   *   데스크톱 앱 입력창과 같은 규칙 (소유자 2026-11-12). */
  /* 입력창 자동 높이 (변경, 2026-11-17)
   * 변경 전 정책: scrollHeight 를 그대로 재서 높이를 정했다 — 최소 높이(62)가 한 줄 공식과 같아 문제없었다.
   * 변경 후 정책: 재는 동안만 최소 높이를 0으로 내린다. 상자 최소 높이(70)가 한 줄 공식(44)보다 커졌기 때문에, 그대로 재면
   *   scrollHeight 가 최소 높이에 바닥돼 한 줄에서도 늘 '여러 줄'로 판정된다(2026-11-13 과 같은 종류의 버그).
   *   내용 높이로 판정·높이를 정하고, 화면 최소 높이는 CSS 가 다시 적용한다.
   * 변경 이유: 입력창 상하 패딩을 줄이고 최소 높이를 늘림 (소유자 2026-11-17).
   * 영향 범위: autosize 의 측정만. 한 줄 가운데·여러 줄 바닥 정렬 규칙, 최대 8줄은 그대로. */
  autosize() {
    const t = this.input
    const cs = getComputedStyle(t)
    const lineH = parseFloat(cs.lineHeight) || 20
    const pad = parseFloat(cs.paddingTop) + parseFloat(cs.paddingBottom) || 0
    const one = lineH + pad
    const max = lineH * 8 + pad
    // 끝의 개행은 빈 줄을 만들지만 scrollHeight 에 잡히지 않는다 — 개행한 순간 바로 높이가 늘게 한 줄을 더한다 (소유자 2026-11-13)
    const trailing = t.value.endsWith('\n') ? lineH : 0
    t.style.height = 'auto'
    t.style.minHeight = '0'
    const content = t.scrollHeight + trailing
    t.style.minHeight = ''
    const h = Math.min(Math.max(content, one), max)
    t.style.height = h + 'px'
    t.style.overflowY = content > max ? 'auto' : 'hidden'
    // 한 줄이면 단추 수직 가운데, 두 줄 이상이면 바닥 (앱과 같은 규칙, 소유자 2026-11-12).
    // 정해진 높이로 판단한다 — 예전엔 scrollHeight 로 봐서 최소 높이가 한 줄보다 크면 늘 '여러 줄'이 됐다 (2026-11-13 검토)
    t.closest('.ws-input-row')?.classList.toggle('multi', h > one + 1)
    this.updateSend()
    this.renderSuggest()
  }

  /* 보내기 단추 비활성 (새) — 글도 첨부도 없으면 누를 수 없게 한다 (데스크톱 앱과 같은 규칙, 소유자 2026-11-12).
   *   글이 바뀔 때마다(autosize)와 첨부가 바뀔 때마다(renderAttach) 다시 계산한다. */
  updateSend() {
    const send = this.el.querySelector('[data-role="send"]')
    if (!send) return
    // 데몬과 끊긴 동안은 보내지 않는다 (쓰던 글은 그대로 — 다시 붙으면 풀린다)
    send.disabled = !this.conn || (!this.input.value.trim() && !this.images.length && !this.files.length)
    send.title = !this.conn ? '데몬과 다시 연결되면 보낼 수 있습니다' : this.busy ? '응답이 끝나면 보냅니다 (대기열 · ⌘↩)' : '보내기 (⌘↩)'
  }

  /* 다음 말 제안 (새) — 턴이 끝나고 응답 중이 아닐 때 데몬에 물어 입력창 위 카드에 보인다 (CLI 와 같은 제안, 소유자 2026-11-12).
   *   카드를 누르면 입력창에만 채워진다(보내지 않는다), 말을 보내거나 대기열에 넣으면 지운다, 대화를 바꾸면 잊는다. */
  async refreshSuggest() {
    if (!this.sid || this.busy) return
    try {
      const r = await post(`/v1/sessions/${enc(this.sid)}/suggest`)
      this.suggestion = (r && r.suggestion) || null
    } catch { this.suggestion = null }
    this.renderSuggest()
  }

  /** 제안 카드 — 응답 중이거나 입력창에 글이 있으면 숨긴다 (CLI 규칙) */
  renderSuggest() {
    const card = this.el.querySelector('.ws-suggest')
    if (!card) return
    const show = this.suggestion && !this.busy && !this.input.value.trim()
    card.hidden = !show
    card.innerHTML = show ? `
      <button type="button" class="ws-suggest-fill" data-ws="suggest" title="눌러서 입력창에 넣기 — 보내기는 직접">
        ${icon('spark', '')}<span>${esc(this.suggestion)}</span>
      </button>
      <button type="button" class="icon-btn sm" data-ws="suggest-off" title="제안 지우기" aria-label="제안 지우기">${icon('x', '')}</button>` : ''
  }

  // ---- 사이드바 ----

  pane(name) { return this.el.querySelector(`.ws-pane[data-pane="${name}"]`) }

  showPane() {
    const p = this.pane(this.tab)
    if (!this.root && this.tab !== 'browser') {
      if (!p.dataset.ready) {
        p.dataset.ready = '1'
        p.innerHTML = `<div class="ws-empty"><strong>저장소 폴더가 없습니다</strong><span class="muted small">제품 정보에서 저장소 폴더를 정하면 터미널 · 탐색기 · Git 을 씁니다.</span></div>`
      }
      return
    }
    if (p.dataset.ready) { if (this.tab === 'terminal') requestAnimationFrame(() => this.fit?.()); return }
    p.dataset.ready = '1'
    if (this.tab === 'terminal') guard(() => this.termStart())
    if (this.tab === 'files') guard(() => this.filesStart())
    if (this.tab === 'git') guard(() => this.gitStart())
    if (this.tab === 'browser') this.browserStart()
  }

  // 터미널: 데몬이 띄운 로그인 셸(PTY). 화면을 닫아도 셸은 남아 다시 붙으면 최근 출력부터 이어 보인다.
  async termStart() {
    const p = this.pane('terminal')
    p.innerHTML = `<div class="ws-bar"><span class="muted small ellipsis">${esc(this.root)}</span><span class="spacer"></span>
      <button class="btn ghost sm" data-ws="term-restart" title="셸을 끝내고 새로 띄웁니다">다시 시작</button></div><div class="ws-term"></div>`
    await loadXterm()
    const box = p.querySelector('.ws-term')
    const term = new window.Terminal({
      fontSize: 12, fontFamily: '"SF Mono", Menlo, Monaco, monospace', cursorBlink: true, scrollback: 5000,
      theme: { background: '#1e1e1e' },
    })
    const fit = new window.FitAddon.FitAddon()
    term.loadAddon(fit)
    term.open(box)
    this.term = term
    this.fit = () => { if (box.offsetWidth > 0 && box.offsetHeight > 0) { try { fit.fit() } catch {} } }
    this.fit()
    new ResizeObserver(() => this.fit()).observe(box)
    let pending = ''
    let sending = false
    const flush = async () => {
      if (sending) return
      sending = true
      while (pending && this.termId) {
        const data = pending
        pending = ''
        await post(`/v1/dev/term/${enc(this.termId)}/input`, { data }).catch(() => {})
      }
      sending = false
    }
    term.onData((d) => { pending += d; flush() })
    let resizeTimer
    term.onResize(({ cols, rows }) => {
      clearTimeout(resizeTimer)
      resizeTimer = setTimeout(() => { if (this.termId) post(`/v1/dev/term/${enc(this.termId)}/resize`, { cols, rows }).catch(() => {}) }, 120)
    })
    await this.termConnect()
  }

  get termKey() { return `xita.term.${this.id}` }

  async termConnect() {
    let id = null
    try { id = sessionStorage.getItem(this.termKey) } catch {}
    let res = null
    if (id) {
      try { res = await openStream('GET', `/v1/dev/term/${enc(id)}/stream`) } catch { id = null }
    }
    if (!id) {
      const r = await post('/v1/dev/term', { cwd: this.root, cols: this.term.cols, rows: this.term.rows })
      id = r.id
      try { sessionStorage.setItem(this.termKey, id) } catch {}
      res = await openStream('GET', `/v1/dev/term/${enc(id)}/stream`)
    } else {
      post(`/v1/dev/term/${enc(id)}/resize`, { cols: this.term.cols, rows: this.term.rows }).catch(() => {})
    }
    this.termId = id
    this.term.reset()
    const myId = id
    readSse(res, (name, data) => {
      if (this.termId !== myId) return
      if (name === 'data') {
        const bin = atob(data)
        const bytes = new Uint8Array(bin.length)
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i)
        this.term.write(bytes)
      } else if (name === 'exit') {
        this.term.write('\r\n\x1b[2m[셸이 끝났습니다 — 다시 시작을 누르세요]\x1b[0m\r\n')
        this.termId = null
        try { sessionStorage.removeItem(this.termKey) } catch {}
      }
    }).catch(() => {}).finally(() => {
      if (this.termId === myId) this.term.write('\r\n\x1b[2m[데몬과 연결이 끊겼습니다 — 다시 시작을 누르세요]\x1b[0m\r\n')
    })
    this.term.focus()
  }

  async termRestart() {
    if (!this.term) return
    const old = this.termId
    this.termId = null
    try { sessionStorage.removeItem(this.termKey) } catch {}
    if (old) await post(`/v1/dev/term/${enc(old)}/close`).catch(() => {})
    await this.termConnect()
  }

  // 탐색기: 폴더는 눌러서 펼치고(처음 한 번만 읽는다), 파일은 아래에 미리 본다 (글은 줄번호와 함께, 그림은 그려서)
  async filesStart() {
    const p = this.pane('files')
    p.innerHTML = `<div class="ws-bar ws-tree-bar"><strong class="small ellipsis" title="${esc(this.root)}">${esc(this.root.split('/').pop())}</strong><span class="spacer"></span>
        <button class="btn ghost sm" data-ws="files-reload" title="목록 새로고침">↻</button></div>
      <div class="ws-tree"></div>
      <div class="ws-preview"><div class="ws-bar"><strong class="small ellipsis ws-file-name">파일을 고르면 여기서 봅니다</strong><span class="spacer"></span><span class="ws-file-acts"></span>
        <button class="btn ghost sm" data-ws="files-reload" title="새로 읽기">새로 읽기</button></div><pre class="ws-code"></pre><iframe class="ws-editor" hidden title="코드 편집기"></iframe><div class="ws-img" hidden><img alt="그림 미리보기"></div></div>`
    p.querySelector('.ws-tree').addEventListener('click', (ev) => {
      const row = ev.target.closest('[data-path]')
      if (row) guard(() => (row.dataset.dir ? this.toggleDir(row) : this.preview(row)))
    })
    await this.filesLoad()
  }

  async filesLoad() {
    const tree = this.pane('files').querySelector('.ws-tree')
    tree.innerHTML = ''
    const top = Object.assign(document.createElement('div'), { className: 'ws-node' })
    top.innerHTML = this.fileRow({ name: this.root.split('/').pop(), dir: true }, this.root, 0)
    tree.appendChild(top)
    await this.toggleDir(top.querySelector('[data-path]'))
  }

  fileRow(e, path, depth) {
    return `<div class="ws-file" data-path="${esc(path)}" ${e.dir ? 'data-dir="1"' : ''} data-depth="${depth}" style="padding-left:${depth * 14 + 8}px">
      <span class="caret">${e.dir ? '▸' : ''}</span><span class="${e.dir ? 'folder' : 'doc'}">${e.dir ? '▰' : '·'}</span><span class="ellipsis">${esc(e.name)}</span></div>`
  }

  async toggleDir(row) {
    const node = row.parentElement
    let kids = node.querySelector(':scope > .ws-kids')
    if (kids) {
      kids.hidden = !kids.hidden
      row.querySelector('.caret').textContent = kids.hidden ? '▸' : '▾'
      return
    }
    const r = await get(`/v1/dev/files?path=${enc(row.dataset.path)}`)
    const depth = Number(row.dataset.depth) + 1
    kids = Object.assign(document.createElement('div'), { className: 'ws-kids' })
    kids.innerHTML = (r.entries || []).map((e) => `<div class="ws-node">${this.fileRow(e, `${row.dataset.path}/${e.name}`, depth)}</div>`).join('') ||
      `<div class="faint small" style="padding-left:${depth * 14 + 26}px">비어 있음</div>`
    node.appendChild(kids)
    row.querySelector('.caret').textContent = '▾'
  }

  async preview(row) {
    const p = this.pane('files')
    p.querySelectorAll('.ws-file.on').forEach((n) => n.classList.remove('on'))
    row.classList.add('on')
    await this.previewPath(row.dataset.path)
  }

  /* 파일 미리보기 (변경, 2026-11-17 — 코드 에디터)
   * 변경 전 정책: 글 파일은 줄 단위 행(.ws-line + CSS counter)으로 읽기 전용 표시했다.
   * 변경 후 정책: 글 파일은 에디터 페이지(editor.html — CodeMirror)를 iframe 으로 띄워 편집·저장한다.
   *   처음만 주소로 열고, 다음 파일부터는 postMessage {type:'open'} 으로 전환(에디터가 저장 안 한 글을 확인 바로 지킨다).
   *   그림은 <img>, too_large·binary 안내는 pre 그대로. 채팅 경로 링크의 줄 번호는 에디터가 그 줄로 스크롤·강조한다.
   * 변경 이유: 탐색기에서 파일 편집·저장, 간이 Zed 수준 코드 에디터 (소유자 2026-11-17).
   * 영향 범위: 탐색기 미리보기만. 앱 탐색기도 같은 에디터 페이지를 WKWebView 로 쓴다. */
  async previewPath(path, line) {
    const p = this.pane('files')
    this.filePath = path
    const name = p.querySelector('.ws-file-name')
    name.textContent = path.split('/').pop()
    name.title = path
    p.querySelector('.ws-file-acts').innerHTML = `<button class="btn ghost sm" data-ws="file-open" data-path="${esc(path)}" title="이 맥의 기본 앱으로 열기">열기</button>
      <button class="btn ghost sm" data-ws="file-reveal" data-path="${esc(path)}" title="Finder 에서 보기">Finder</button>`
    const r = await get(`/v1/dev/file?path=${enc(path)}`)
    const code = p.querySelector('.ws-code')
    const img = p.querySelector('.ws-img')
    const ed = p.querySelector('.ws-editor')
    const ln = Number(line) || 0
    if (r.image) {
      code.hidden = true
      code.innerHTML = ''
      ed.hidden = true
      img.hidden = false
      img.querySelector('img').src = r.image
      return
    }
    img.hidden = true
    img.querySelector('img').removeAttribute('src')
    if (r.text != null) {
      code.hidden = true
      ed.hidden = false
      if (!ed.src) ed.src = `editor.html#token=${enc(token)}&path=${enc(path)}&theme=${resolvedTheme()}${ln ? `&line=${ln}` : ''}`
      else ed.contentWindow?.postMessage({ type: 'open', path, line: ln }, location.origin)
      return
    }
    ed.hidden = true
    code.hidden = false
    code.textContent = r.note === 'too_large' ? `파일이 커서(${Math.round(r.size / 1024)}KB) 미리 보지 않습니다. 열기를 누르세요.`
      : '글자 파일이 아니라 미리 볼 수 없습니다.'
    code.scrollTop = 0
  }

  // Git: 구성마다의 저장소(모노레포면 하나), 바뀐 파일·diff·최근 커밋, 확인 후 커밋
  async gitStart() {
    const p = this.pane('git')
    p.innerHTML = `<div class="ws-bar"><select class="ws-repo" hidden></select><strong class="small ws-branch"></strong><span class="spacer"></span>
      <button class="btn ghost sm" data-ws="git-reload">새로 읽기</button></div>
      <div class="ws-git"><div class="ws-changes"></div><pre class="ws-diff ws-code"></pre>
      <div class="ws-commit"><input type="text" placeholder="커밋 메시지"><button class="btn sm" data-ws="git-commit">모두 커밋</button></div>
      <div class="ws-log-list small"></div></div>`
    const dirs = [...(state.portfolio?.products?.find((x) => x.id === this.id)?.components || []).map((c) => c.path).filter(Boolean), this.root]
    const r = await post('/v1/dev/git/repos', { dirs })
    this.repos = r.repos || []
    const sel = p.querySelector('.ws-repo')
    sel.hidden = this.repos.length < 2
    sel.innerHTML = this.repos.map((x) => `<option value="${esc(x)}">${esc(x.split('/').pop())}</option>`).join('')
    sel.addEventListener('change', () => guard(() => this.gitLoad()))
    p.querySelector('.ws-changes').addEventListener('click', (ev) => {
      const row = ev.target.closest('[data-change]')
      if (!row) return
      p.querySelectorAll('[data-change].on').forEach((n) => n.classList.remove('on'))
      row.classList.add('on')
      guard(async () => {
        const d = await get(`/v1/dev/git/diff?repo=${enc(sel.value)}&path=${enc(row.dataset.change)}`)
        this.paintDiff(d.text || '')
      })
    })
    if (!this.repos.length) {
      p.querySelector('.ws-git').innerHTML = '<div class="ws-empty"><strong>git 저장소가 아닙니다</strong></div>'
      return
    }
    await this.gitLoad()
  }

  async gitLoad() {
    const p = this.pane('git')
    const repo = p.querySelector('.ws-repo')?.value
    if (!repo) return
    const r = await get(`/v1/dev/git?repo=${enc(repo)}`)
    p.querySelector('.ws-branch').textContent = `⎇ ${r.branch}`
    const color = (c) => (c.includes('?') || c.includes('A') ? 'var(--green)' : c.includes('D') ? 'var(--red)' : c.includes('M') ? 'var(--orange)' : 'var(--text-2)')
    p.querySelector('.ws-changes').innerHTML = (r.changes || []).length
      ? `<div class="nav-label">바뀐 파일 ${r.changes.length}</div>${r.changes.map((c) => `<div class="ws-change" data-change="${esc(c.path)}"><code style="color:${color(c.code)}">${esc(c.code)}</code><span class="ellipsis">${esc(c.path)}</span></div>`).join('')}`
      : '<div class="empty">바뀐 파일이 없습니다.</div>'
    p.querySelector('.ws-diff').innerHTML = ''
    p.querySelector('.ws-commit').hidden = !(r.changes || []).length
    p.querySelector('.ws-log-list').innerHTML = `<div class="nav-label">최근 커밋</div>${(r.log || []).map((l) => `<div class="ellipsis muted">${esc(l)}</div>`).join('')}`
  }

  paintDiff(text) {
    this.pane('git').querySelector('.ws-diff').innerHTML = text.split('\n').slice(0, 4000).map((l) => {
      const c = l.startsWith('+') ? 'add' : l.startsWith('-') ? 'del' : l.startsWith('@@') ? 'hunk' : ''
      return `<span class="${c}">${esc(l) || ' '}</span>`
    }).join('\n')
  }

  async gitCommit() {
    const p = this.pane('git')
    const repo = p.querySelector('.ws-repo').value
    const input = p.querySelector('.ws-commit input')
    const message = input.value.trim()
    if (!message) { toast('커밋 메시지를 적어 주세요', 'error'); input.focus(); return }
    if (!confirm(`${repo.split('/').pop()} 의 모든 변경을 올리고 커밋할까요?\n\n${message}\n\npush 는 하지 않습니다.`)) return
    const r = await post('/v1/dev/git/commit', { repo, message })
    if (r.ok) { input.value = ''; toast('커밋했습니다', 'ok') } else toast(`커밋하지 못했습니다 — ${(r.output || '').slice(0, 300)}`, 'error')
    await this.gitLoad()
  }

  /* 채팅 링크 → 사이드바 브라우저 (새, 2026-11-19)
   * 변경 전 정책: 채팅에서 브라우저 패널로 주소를 보내는 경로가 없었다(패널은 자기 주소창·제품 web_url 로만 열림).
   * 변경 후 정책: 사이드바를 열고 브라우저 탭으로 바꾼 뒤 그 주소를 띄운다. 이미 떠 있으면 주소만 바꾼다.
   * 변경 이유: 채팅 링크를 사이드바 브라우저에서 열기 (사용자 처리메모 11, 2026-11-19). 앱과 웹을 같이 맞춘다.
   * 영향 범위: 브라우저 탭. 화면 안 띄우기를 막는 사이트는 기존 안내대로 '새 탭' 단추로 연다. */
  openInBrowser(url) {
    this.tab = 'browser'
    if (!this.sideOpen) { this.sideOpen = true; this.sideUser = true }
    this.layout()
    const p = this.pane('browser')
    if (!p.querySelector('iframe')) { this.browserStart(url); return }
    const input = p.querySelector('.ws-addr input')
    if (input) input.value = url
    p.querySelector('iframe').src = url
  }

  // 브라우저: 화면 안 미리보기. 다른 사이트를 띄우는 것이라 앞뒤 이동은 그 페이지 안에서 하고, 막는 사이트는 새 탭으로 연다.
  browserStart(startUrl) {
    const p = this.pane('browser')
    const start = startUrl || state.portfolio?.products?.find((x) => x.id === this.id)?.web_url || 'http://localhost:3000'
    p.innerHTML = `<form class="ws-bar ws-addr"><button type="button" class="btn ghost sm" data-ws="web-reload" title="새로 읽기">↻</button>
      <input type="text" value="${esc(start)}" placeholder="주소 (예: localhost:3000)">
      <button type="button" class="btn ghost sm" data-ws="web-tab" title="새 탭에서 열기">새 탭</button></form>
      <div class="ws-web"><iframe title="미리보기" referrerpolicy="no-referrer"></iframe></div>
      <div class="faint small ws-web-note">화면 안에 띄우는 것을 막는 사이트는 비어 보입니다 — 새 탭으로 여세요.</div>`
    const form = p.querySelector('form')
    const go = () => {
      let s = form.querySelector('input').value.trim()
      if (!s) return
      if (!s.includes('://')) s = (s.startsWith('localhost') || s.startsWith('127.') ? 'http://' : 'https://') + s
      form.querySelector('input').value = s
      p.querySelector('iframe').src = s
    }
    form.addEventListener('submit', (ev) => { ev.preventDefault(); go() })
    go()
  }
}

/* 제품 채팅 열기 (변경)
 * 변경 전 정책: 제품 채팅은 그 폴더의 최근 대화(또는 마지막으로 보던 대화)를 열었다.
 * 변경 후 정책: `sid` 를 주면(보고함의 물어보기·대화 보기) 그 대화를 연다 — 처음 여는 채팅이면 시작할 때, 이미 떠 있으면 바로 바꾼다
 *   (응답이 도는 중이면 바꾸지 않고 알린다). 연 뒤 주소에서 세션은 빼 뒤로 가기가 그 대화로 다시 바꾸지 않게 한다.
 *   새로고침하면 주소가 아니라 이 탭에서 보던 대화를 연다 (Workspace.start, 2026-11-16).
 * 변경 이유: 보고함에서 제안 대화를 바로 열게 (소유자 2026-11-13).
 * 영향 범위: xita 웹 제품 채팅을 여는 경로. sid 가 없으면 전과 같다.
 *
 * (변경, 2026-12-23) 현황을 받은 뒤에 연다
 * 변경 전 정책: 현황(저장소 폴더를 아는 곳)을 아직 못 받았어도 채팅을 열었다. 폴더 없는 빈 새 대화를 만들었다가, 현황이 오면
 *   폴더로 다시 열었다. 버려진 화면의 늦은 응답이 '보던 대화' 기억을 빈 대화로 덮어, 기록이 있는데 빈 대화가 열렸다.
 * 변경 후 정책: 현황을 받을 때까지 '불러오는 중'을 보이고, 오면 연다. 못 받으면 알리고 대화를 만들지 않는다. 폴더가 바뀌어
 *   새로 만든 화면이 있으면 버려진 화면은 대화를 열거나 기억하지 않고 지켜보기도 끊는다.
 * 변경 이유: 웹을 열자마자 채팅으로 가면 가끔 이전 대화 대신 빈 대화가 보였다.
 * 영향 범위: 현황이 오기 전에 여는 제품 채팅, 폴더가 바뀐 제품 채팅. 현황을 받은 뒤에는 전과 같다. */
function mountWorkspace(id, sid) {
  const main = $('#main')
  if (!state.portfolio) {
    main.classList.remove('full')
    main.innerHTML = '<div class="empty" data-chat-wait>대화를 불러오는 중…</div>'
    ;(portfolioPending || loadPortfolio()).then(() => {
      const [page, pid] = route().slice(2).split('/').map(decodeURIComponent)
      if (page === 'p' && pid === id) render()
    }, () => {
      const box = main.querySelector('[data-chat-wait]')
      if (box) box.textContent = '제품 정보를 불러오지 못해 대화를 열지 못했습니다. 새로고침해 주세요.'
    })
    return
  }
  const p = state.portfolio?.products?.find((x) => x.id === id)
  if (!p && !item('products', id)) {
    // 기획 확정 직후·생성 중엔 아직 목록에 없을 수 있다 — 새로 읽고 다시 연다
    main.classList.remove('full')
    main.innerHTML = `<div class="empty">제품을 불러오는 중… 방금 만든 제품이라면 잠시 후 나타납니다.</div>`
    Promise.all([loadPortfolio().catch(() => {}), loadWorkspace().catch(() => {})]).then(() => render())
    return
  }
  const root = productRootOf(p)
  let ws = workspaces.get(id)
  // 저장소 폴더가 바뀌었으면 (도는 턴이 없을 때) 새 폴더로 다시 연다
  if (ws && ws.root !== root && !ws.busy) {
    if (ws.termId) post(`/v1/dev/term/${enc(ws.termId)}/close`).catch(() => {})
    try { sessionStorage.removeItem(ws.termKey) } catch {}
    try { sessionStorage.removeItem(ws.sidKey) } catch {}
    ws.dead = true
    ws.watcher?.abort()
    ws = null
  }
  if (!ws) { ws = new Workspace(id, root); workspaces.set(id, ws) }
  if (sid) {
    openSessionIn(ws, sid)
    history.replaceState(null, '', `#/p/${enc(id)}/chat`)
  }
  main.classList.add('full')
  // 새로 붙일 때만 최신 응답으로 내린다 (이미 떠 있는 채팅을 다시 그릴 때는 읽던 자리를 둔다 — Workspace.shown 주석)
  const entered = main.firstChild !== ws.el || main.childNodes.length !== 1
  if (entered) main.replaceChildren(ws.el)
  ws.shown(entered)
}

/** 채팅에서 그 대화를 연다 (시작 전이면 시작할 때, 응답이 도는 중이면 알리고 그대로) */
function openSessionIn(ws, sid) {
  if (!ws.started) ws.wantSid = sid
  else if (ws.sid === sid) return
  else if (ws.busy) toast('응답이 도는 중이라 그 대화로 바꾸지 못했습니다 — 응답이 끝난 뒤 다시 여세요', 'error')
  else guard(async () => { await ws.open(sid); await ws.refreshSessions() })
}

/* 명령 팔레트 ⌘K (새, 2026-11-14)
 * 변경 전 정책: 화면·제품·대화로 가려면 사이드바와 머리줄 메뉴를 차례로 눌러야 했다.
 * 변경 후 정책: ⌘K(맥이 아니면 Ctrl+K)로 한 창에서 화면(사이드바 메뉴)·제품(현황·채팅)·지금 떠 있는 채팅의 대화와 명령을 찾는다.
 *   찾기 칸 글이 이름·설명에 들어간 것만, ↑↓ 고르기 · ↩ 열기 · Esc 닫기. 명령을 고르면 그 채팅 입력창에 채운다(보내지 않는다).
 *   터미널 안에서 누른 ⌘K 는 터미널 것이다. 다시 누르면 닫는다.
 * 변경 이유: 어디서든 바로 가게 (2026-11-14).
 * 영향 범위: xita 웹 전역 단축키 하나. */
function visibleChat() {
  return [...workspaces.values(), deskChat, globalChat].find((w) => w?.el.isConnected) || null
}

function openPalette() {
  const ws = visibleChat()
  const items = []
  // 에이전트 행(.nav-agent)은 대화 바로가기라 팔레트에서 뺀다 — 대화 항목은 아래 ws.sessions 가 이미 넣는다 (2026-11-17)
  for (const a of document.querySelectorAll('#nav a.nav-item:not(.nav-agent)')) {
    const label = a.querySelector('.label')?.textContent?.trim()
    if (!label) continue
    const href = a.getAttribute('href')
    const product = href.startsWith('#/p/')
    items.push({ group: product ? '제품' : '화면', label, detail: product ? '현황' : '', run: () => { if (product) wsMode.set(decodeURIComponent(href.slice(4)), 'overview'); location.hash = product ? `${href}/overview` : href } })
    if (product) items.push({ group: '제품', label, detail: '채팅', run: () => { location.hash = `${href}/chat` } })
  }
  if (ws) {
    for (const s of ws.sessions) items.push({ group: '이 채팅의 대화', label: s.title || s.id, detail: s.id === ws.sid ? '지금 대화' : s.busy ? '작업 중' : '', run: () => guard(() => ws.open(s.id)) })
    for (const c of ws.cmds) items.push({ group: '명령', label: c.name, detail: [c.args, c.about].filter(Boolean).join(' · '), run: () => { ws.input.value = `${c.name} `; ws.autosize(); ws.input.focus() } })
  }
  openModal('<div class="palette"><input type="text" class="palette-q" placeholder="화면 · 제품 · 대화 · 명령 찾기" autocomplete="off" aria-label="찾기"><div class="palette-list" role="listbox"></div><div class="palette-hint small muted">↑↓ 고르기 · ↩ 열기 · Esc 닫기</div></div>')
  const m = $('#modal')
  const q = m.querySelector('.palette-q')
  const list = m.querySelector('.palette-list')
  let shown = []
  let at = 0
  const draw = () => {
    const f = q.value.trim().toLowerCase()
    shown = items.filter((it) => !f || `${it.label} ${it.detail} ${it.group}`.toLowerCase().includes(f)).slice(0, 60)
    at = Math.max(0, Math.min(at, shown.length - 1))
    let group = ''
    list.innerHTML = shown.map((it, i) => {
      const head = it.group !== group ? `<div class="nav-label">${esc((group = it.group))}</div>` : ''
      return `${head}<button type="button" class="palette-row${i === at ? ' on' : ''}" data-i="${i}"><span class="ellipsis">${esc(it.label)}</span>${it.detail ? `<span class="small muted ellipsis">${esc(it.detail)}</span>` : ''}</button>`
    }).join('') || '<div class="empty small">맞는 것이 없습니다</div>'
    list.querySelector('.on')?.scrollIntoView({ block: 'nearest' })
  }
  const pick = (i) => { const it = shown[i]; if (!it) return; closeModal(); it.run() }
  list.addEventListener('click', (ev) => { const b = ev.target.closest('[data-i]'); if (b) pick(Number(b.dataset.i)) })
  q.addEventListener('input', () => { at = 0; draw() })
  q.addEventListener('keydown', (ev) => {
    if (ev.isComposing) return
    if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') { ev.preventDefault(); at = (at + (ev.key === 'ArrowDown' ? 1 : -1) + shown.length) % Math.max(shown.length, 1); draw() }
    else if (ev.key === 'Enter') { ev.preventDefault(); pick(at) }
  })
  draw()
  q.focus()
}

document.addEventListener('keydown', (ev) => {
  const mod = /Mac|iPhone|iPad/.test(navigator.platform) ? ev.metaKey : ev.ctrlKey
  if (!mod || ev.altKey || ev.shiftKey || ev.isComposing || ev.key?.toLowerCase() !== 'k') return
  if (ev.target?.closest?.('.ws-term')) return
  ev.preventDefault()
  if (document.querySelector('#modal .palette')) closeModal()
  else openPalette()
})

/* 보고함 대화 (새)
 * 변경 전 정책: 없음 — 제품 없는 제안은 대화할 곳이 없었다.
 * 변경 후 정책: 제품 없는 제안의 물어보기·대화 보기는 `#/desk/chat/{세션}` 에서 연다. 제품 채팅과 같은 채팅(승인 카드·대기열·
 *   제안 막대 포함)이고 저장소 폴더가 없어 오른쪽 사이드바(터미널 등)는 숨긴다. 머리 오른쪽 '보고함으로'.
 * 변경 이유: 제품 없는 제안도 물어보며 결정하게 (소유자 2026-11-13).
 * 영향 범위: 보고함에서 연 제품 없는 제안 대화만. */
let deskChat = null
function mountDeskChat(sid) {
  const main = $('#main')
  if (!deskChat) {
    deskChat = new Workspace('', null)
    deskChat.el.classList.add('ws-desk-chat')
    deskChat.sideOpen = false
    deskChat.el.querySelector('.ws-top .segmented')?.replaceWith(Object.assign(document.createElement('a'), { className: 'btn ghost sm', href: '#/desk', textContent: '보고함으로' }))
    // 사이드바 단추는 지우지 않고 숨긴다 (layout() 이 그 단추를 찾는다)
    const side = deskChat.el.querySelector('[data-ws="side"]')
    if (side) side.hidden = true
    deskChat.el.querySelector('.ws-placeholder').textContent = '제품 없는 제안의 대화입니다. 무엇이든 물어보세요.'
    deskChat.layout()
  }
  if (sid) {
    openSessionIn(deskChat, sid)
    history.replaceState(null, '', '#/desk/chat')
  }
  main.classList.add('full')
  const entered = main.firstChild !== deskChat.el || main.childNodes.length !== 1
  if (entered) main.replaceChildren(deskChat.el)
  deskChat.shown(entered)
  deskChat.el.querySelector('.ws-name').textContent = '보고함 대화'
  deskChat.el.querySelector('.ws-icon').innerHTML = icon('desk', '')
}

/* 전역 채팅 (새) — 제품 전체를 관리하는 폴더 없는 대화
 * 변경 전 정책: 폴더 없는 대화(작업 폴더 없이 열어 데몬이 워크스페이스 루트에서 일하는 세션)는
 *   보고함 제안 대화(#/desk/chat)로만 열 수 있었다.
 * 변경 후 정책: #/chat(전역 채팅)에서 같은 폴더 없는 세션을 연다. 보고함 대화와 별도 화면·탭 복원 키
 *   (xita.chat.sid.global)를 쓰고, 머리 오른쪽은 '현황으로'. #/chat/{세션} 으로 특정 대화를 열 수 있다.
 * 변경 이유: 앱·웹에서 제품 전체를 관리하는 전역 채팅 진입점 — 워크스페이스 폴더에서 xita 실행과 같다 (소유자 요청).
 * 영향 범위: 새 라우트 하나. 보고함 대화·제품 채팅의 동작은 그대로. */
let globalChat = null
function mountGlobalChat(sid) {
  const main = $('#main')
  if (!globalChat) {
    globalChat = new Workspace('global', null)
    globalChat.el.classList.add('ws-desk-chat')
    globalChat.sideOpen = false
    globalChat.el.querySelector('.ws-top .segmented')?.replaceWith(Object.assign(document.createElement('a'), { className: 'btn ghost sm', href: '#/home', textContent: '현황으로' }))
    // 사이드바 단추는 지우지 않고 숨긴다 (layout() 이 그 단추를 찾는다)
    const side = globalChat.el.querySelector('[data-ws="side"]')
    if (side) side.hidden = true
    globalChat.el.querySelector('.ws-placeholder').textContent = '제품 전체를 관리하는 대화입니다. 무엇이든 시켜보세요.'
    globalChat.layout()
  }
  if (sid) {
    openSessionIn(globalChat, sid)
    history.replaceState(null, '', '#/chat')
  }
  main.classList.add('full')
  const entered = main.firstChild !== globalChat.el || main.childNodes.length !== 1
  if (entered) main.replaceChildren(globalChat.el)
  globalChat.shown(entered)
  globalChat.el.querySelector('.ws-name').textContent = '전역 채팅'
  globalChat.el.querySelector('.ws-icon').innerHTML = icon('chat', '')
}

// ---- 승인 (에이전트 요청 · 정책표) ----------------------------------------------

const ACTION_LABEL = { 'work.ship': '출시', 'release.complete': '출시 완료', deploy: '배포', 'store.listing': '등록정보 업로드' }

/* 전용 승인 화면 제거 (변경, 2026-11-20)
 * 변경 전 정책: #/approvals 에서 에이전트 승인 요청(출시·출시 완료·배포·등록정보)을 기다리는 요청/최근으로 보고 그 자리에서 승인·거절했다(approvalsPage·approvalRow).
 * 변경 후 정책: 전용 승인 화면과 사이드바 '승인' 메뉴를 뺀다. 승인은 채팅 안 카드(OwnerBar/renderOwner)에서 한다.
 * 변경 이유: 앱·웹은 제품 관리 전용 — CLI 실행 승인 큐를 앱·웹에서 볼 필요 없다 (사용자 2026-11-20).
 * 영향 범위: #/approvals 라우트·메뉴. decideApproval·loadApprovals·approval-approve/reject 액션은 채팅이 계속 쓴다. */

async function decideApproval(id, decision) {
  const r = await post(`/v1/approvals/${enc(id)}`, { decision })
  const st = String(r.approval?.status || '').toUpperCase()
  toast(decision === 'reject' ? '거절했습니다' : st === 'FAILED' ? `실행 실패: ${r.approval?.result || ''}` : `승인했습니다 · ${term(st)}`, st === 'FAILED' ? 'error' : 'ok')
  await loadApprovals()
  await reloadAndRender()
}

// ---- 배포 (빌드·Play 업로드) ---------------------------------------------------

const TRACK_KO = { internal: '내부 테스트', alpha: '비공개 테스트', beta: '공개 테스트', production: '프로덕션' }

function jobBox(j) {
  if (!j) return ''
  const title = j.track === 'sync' ? '전체 동기화' : j.track === 'listing'
    ? (j.dry_run ? '등록정보 리허설' : '등록정보 업로드')
    : `${j.dry_run ? '리허설' : '배포'} · ${TRACK_KO[j.track] || j.track}`
  return `<div class="card section" id="deploy-job" data-job="${esc(j.id)}">
    <div class="card-head"><h3>${esc(title)}</h3>${chip(j.status === 'done' ? 'DONE' : j.status === 'failed' ? 'FAILED' : 'RUNNING')}</div>
    <pre class="msg tool" style="max-height:320px;overflow:auto;margin:0">${esc((j.log || []).join('\n') || '시작하는 중…')}</pre>
    ${listingDiff(j.result)}
    ${j.result?.error ? `<div class="small down" style="margin-top:8px">${esc(j.result.error)}</div>` : ''}
  </div>`
}

/** 리허설 결과: 라이브와 다른 칸의 처음 다른 줄 */
function listingDiff(result) {
  const live = result?.live
  if (!live?.checked) return ''
  const FIELD = { title: '앱 이름', short: '짧은 설명', full: '자세한 설명' }
  const rows = (live.langs || []).flatMap((l) => (l.fields || []).map((f) => `<div class="small" style="margin-top:8px"><b>${esc(l.lang)} ${esc(FIELD[f.field] || f.field)}</b>
      <div class="muted">올릴 문구: ${esc(f.ours)}</div><div class="muted">라이브: ${esc(f.live)}</div></div>`))
  if (rows.length) return rows.join('')
  return live.changed ? '' : '<div class="small" style="margin-top:8px">올릴 문구가 라이브와 같습니다.</div>'
}

async function deployTab(id) {
  const d = await get(`/v1/deploy/${enc(id)}`)
  if (!d.android) return `<div class="card empty">${esc(d.message || 'Android 앱이 아닙니다.')} 배포는 Android(Google Play)만 지원합니다.</div>`
  const tracks = d.tracks && !d.tracks.error ? Object.entries(d.tracks) : []
  const job = d.last_job
  if (job?.status === 'running') pollDeploy(job.id)
  return `<div class="grid-2">
    <div class="card"><div class="card-head"><h3>스토어</h3></div>
      <dl class="kv"><dt>패키지</dt><dd>${esc(d.package || '—')}</dd><dt>로컬 versionCode</dt><dd>${esc(d.version_code ?? '—')}</dd>
        ${tracks.map(([k, c]) => `<dt>${esc(TRACK_KO[k] || k)}</dt><dd>${esc(c)}</dd>`).join('')}</dl>
      ${d.tracks?.error ? `<div class="small down" style="margin-top:8px">트랙 조회 실패 · ${esc(d.tracks.error)}</div>` : ''}
      ${!d.play_key ? `<div class="small warn" style="margin-top:8px">Play 키가 없어 리허설(빌드)만 할 수 있습니다 · <a href="#/settings">설정</a></div>` : ''}
      ${!d.gradlew ? `<div class="small down" style="margin-top:8px">gradlew 가 없습니다</div>` : ''}
      ${d.signing_problem ? `<div class="small down" style="margin-top:8px">${esc(d.signing_problem)}</div>` : ''}
    </div>
    <form class="card" data-act="deploy-start" data-product="${esc(id)}">
      <div class="card-head"><h3>배포하기</h3></div>
      <label class="small muted">트랙</label>
      <select name="track">${['internal', 'alpha', 'beta', 'production'].map((t) => `<option value="${t}">${TRACK_KO[t]}</option>`).join('')}</select>
      <label class="small muted" style="margin-top:8px;display:block">출시 노트 (한국어)</label><textarea name="notes" rows="2"></textarea>
      <label class="small muted" style="margin-top:8px;display:block">출시 노트 (English)</label><textarea name="notes_en" rows="2"></textarea>
      <label class="small muted" style="margin-top:8px;display:block">출시 노트 (日本語, 선택)</label><textarea name="notes_ja" rows="2"></textarea>
      <label class="row small" style="margin-top:8px"><input type="checkbox" name="bump" checked> 숫자로 적힌 versionCode 면 1 올리기</label>
      <label class="row small" style="margin-top:4px"><input type="checkbox" name="submit"> 프로덕션이면 심사까지 제출 (출시 이력이 없는 앱은 초안)</label>
      <div class="small faint" style="margin-top:8px">기본 트랙은 내부 테스트입니다. 프로덕션은 체크하지 않으면 Play Console 에 초안으로 올라갑니다. versionCode 가 git 커밋 수로 정해지는 앱은 커밋한 뒤 배포하세요. 첫 출시 노트는 변경 사항이 아니라 앱 소개로 씁니다.</div>
      <div class="row" style="margin-top:12px"><span class="spacer"></span>
        <button class="btn sm" type="button" data-act="deploy-notes" data-product="${esc(id)}"${d.play_key ? '' : ' disabled'} title="빌드·업로드 없이 이 트랙 릴리스의 노트만 바꿉니다">노트만 갱신</button>
        <button class="btn sm" type="button" data-act="deploy-dry" data-product="${esc(id)}">리허설 (빌드만)</button>
        <button class="btn primary sm"${d.play_key && d.gradlew && !d.signing_problem ? '' : ' disabled'}>배포</button></div>
    </form>
  </div>${await adIdsCard(id)}${jobBox(job)}`
}

/* 광고 ID
 * 변경 전 정책: xita 웹에서 광고 ID 를 넣을 곳이 없어 앱 저장소를 직접 고쳐야 했다.
 * 변경 후 정책: 배포 탭에서 앱 ID·배너·전면·리워드를 고친다. 바꾼 칸만 보내고, 광고 단위를 비우면 테스트 ID 로 돌아간다.
 * 변경 이유: 옛 대시보드·웹 콘솔의 광고 ID 화면을 옮긴다 (소유자 지시, 포트폴리오 도구 이식 2026-11-06).
 * 영향 범위: 앱 저장소의 AdIds.kt·매니페스트. 커밋은 하지 않는다. AdIds.kt 가 없는 앱에는 보이지 않는다. */
async function adIdsCard(id) {
  const a = await get(`/v1/portfolio/adids/${enc(id)}`).catch(() => null)
  if (!a?.found) return ''
  const ids = a.ids || {}
  const field = (name, label, hint) => `<label class="small muted" style="margin-top:8px;display:block">${esc(label)}</label><input name="${name}" value="${esc(ids[name] || '')}" placeholder="${esc(hint)}">`
  return `<form class="card section" data-act="adids-save" data-product="${esc(id)}">
    <div class="card-head"><h3>광고 ID</h3><button class="btn sm">저장</button></div>
    ${field('app_id', '앱 ID (매니페스트)', 'ca-app-pub-0000000000000000~0000000000')}
    ${field('banner', '배너', 'ca-app-pub-0000000000000000/0000000000')}
    ${field('interstitial', '전면', '비우면 테스트 ID')}
    ${field('rewarded', '리워드', '비우면 테스트 ID')}
    ${ids.native ? `<div class="small muted" style="margin-top:8px">네이티브 ${esc(ids.native)} (여기서 고치지 않습니다)</div>` : ''}
    <div class="small faint" style="margin-top:8px">앱 저장소 파일만 고칩니다. 커밋하고 배포해야 스토어에 반영됩니다.</div>
  </form>`
}

function deployOpts(f) {
  return {
    track: f.elements.track.value, notes: f.elements.notes.value.trim() || null, notes_en: f.elements.notes_en.value.trim() || null,
    notes_ja: f.elements.notes_ja.value.trim() || null, bump: f.elements.bump.checked, submit: f.elements.submit.checked,
  }
}

async function startDeploy(product, opts) {
  if (opts.track === 'production' && !opts.dry_run) {
    const what = opts.notes_only ? '프로덕션 출시 노트 갱신' : opts.submit ? '프로덕션 배포 + 심사 제출' : '프로덕션 배포(초안)'
    const typed = prompt(`${what}입니다. 확인하려면 제품 id(${product})를 입력하세요.`)
    if (typed !== product) return toast('취소했습니다', 'ok')
    opts.confirmed = true
  }
  const r = await post(`/v1/deploy/${enc(product)}`, opts)
  toast(opts.notes_only ? '노트 갱신을 시작했습니다' : opts.dry_run ? '리허설을 시작했습니다' : '배포를 시작했습니다', 'ok')
  await render()
  pollDeploy(r.job)
}

function pollDeploy(id) {
  if (state.deployJob === id) return
  state.deployJob = id
  const tick = async () => {
    if (state.deployJob !== id) return
    const box = document.getElementById('deploy-job')
    let j
    try { j = (await get(`/v1/deploy/jobs/${enc(id)}`)).job } catch { state.deployJob = null; return }
    if (box && box.dataset.job === id) box.outerHTML = jobBox(j)
    if (j.status === 'running' && /\/(deploy|listing)$|^#\/activity/.test(route())) setTimeout(tick, 2000)
    else {
      state.deployJob = null
      // 동기화가 끝나면 새 커밋을 보여 준다
      if (j.track === 'sync' && j.status !== 'running' && route().startsWith('#/activity')) render()
    }
  }
  setTimeout(tick, 1500)
}

// ---- 스토어 등록정보 -------------------------------------------------------------

const LISTING_LANGS = ['ko-KR', 'en-US', 'ja-JP']
const LISTING_SOURCE = { record: '제품 기록', seed: '기본값' }

function listingField(lang, field, value, label, max, rows) {
  const name = `${field}:${lang}`
  const count = max ? ` <span class="faint">${[...(value || '')].length}/${max}</span>` : ''
  const input = rows
    ? `<textarea name="${esc(name)}" rows="${rows}">${esc(value || '')}</textarea>`
    : `<input name="${esc(name)}" value="${esc(value || '')}">`
  return `<label class="small muted" style="margin-top:8px;display:block">${esc(label)}${count}</label>${input}`
}

async function listingTab(id) {
  const d = await get(`/v1/store-listing/${enc(id)}`)
  if (!d.android) return `<div class="card empty">${esc(d.message || 'Android 앱이 아닙니다.')} 등록정보는 Google Play 앱만 지원합니다.</div>`
  const job = d.last_job
  if (job?.status === 'running') pollDeploy(job.id)
  const langs = [...new Set([...LISTING_LANGS, ...Object.keys(d.listing || {})])]
  const langForm = (lang, i) => {
    const t = d.listing?.[lang] || {}
    const a = d.assets?.langs?.[lang]
    return `<details class="section"${i === 0 ? ' open' : ''}>
      <summary class="row"><b>${esc(lang)}</b>${d.listing?.[lang] ? '' : ' <span class="small faint">없음</span>'}${a ? ` <span class="small muted">스크린샷 ${a.screenshots.length}장</span>` : ''}</summary>
      ${listingField(lang, 'title', t.title, '앱 이름', d.limits.title)}
      ${listingField(lang, 'short', t.short, '짧은 설명', d.limits.short)}
      ${listingField(lang, 'full', t.full, '자세한 설명', d.limits.full, 12)}
      ${listingField(lang, 'keywords', (t.keywords || []).join(', '), '노리는 검색어 (쉼표로 구분, Play 에는 올라가지 않습니다)')}
    </details>`
  }
  const problems = [...(d.problems || []), ...(d.asset_problems || [])]
  return `<div class="grid-2">
    <div class="card"><div class="card-head"><h3>올리기</h3>${d.source ? `<span class="small muted">문구 출처 · ${esc(LISTING_SOURCE[d.source] || d.source)}</span>` : ''}</div>
      <dl class="kv"><dt>패키지</dt><dd>${esc(d.package || '—')}</dd><dt>아이콘</dt><dd>${d.assets?.icon ? '있음' : '없음'}</dd></dl>
      ${problems.length ? `<div class="small warn" style="margin-top:8px">${problems.slice(0, 6).map(esc).join('<br>')}${problems.length > 6 ? `<br>외 ${problems.length - 6}건` : ''}</div>` : ''}
      ${!d.play_key ? `<div class="small warn" style="margin-top:8px">Play 키가 없어 라이브 비교와 업로드를 할 수 없습니다 · <a href="#/settings">설정</a></div>` : ''}
      <label class="row small" style="margin-top:8px"><input type="checkbox" id="listing-no-images"${d.asset_problems?.length ? ' checked' : ''}> 문구만 올리기 (스토어의 이미지는 그대로)</label>
      <div class="small faint" style="margin-top:8px">저장한 문구를 올립니다. 이미지는 앱 저장소 docs/store 의 파일을 쓰고, 기존 스크린샷을 지운 뒤 다시 올립니다. 업로드는 Play 검토 뒤 스토어에 반영됩니다. 카테고리·태그는 Play Console 에서 직접 합니다.</div>
      <div class="row" style="margin-top:12px"><span class="spacer"></span>
        <button class="btn sm" type="button" data-act="listing-dry" data-product="${esc(id)}">라이브와 비교</button>
        <button class="btn primary sm" type="button" data-act="listing-upload" data-product="${esc(id)}"${d.play_key ? '' : ' disabled'}>스토어에 올리기</button></div>
    </div>
    <form class="card" data-act="listing-save" data-product="${esc(id)}" data-langs="${esc(langs.join(','))}">
      <div class="card-head"><h3>문구</h3><button class="btn sm">저장</button></div>
      ${langs.map(langForm).join('')}
    </form>
  </div>${jobBox(job)}`
}

function listingFromForm(f) {
  const out = {}
  for (const lang of f.dataset.langs.split(',')) {
    const val = (field) => f.elements[`${field}:${lang}`].value.trim()
    const [title, short, full] = [val('title'), val('short'), val('full')]
    if (!title && !short && !full) continue
    out[lang] = { title, short, full, keywords: val('keywords').split(',').map((k) => k.trim()).filter(Boolean) }
  }
  return out
}

async function startListing(product, opts) {
  if (!opts.dry_run) {
    const what = opts.no_images ? '문구' : '문구와 이미지'
    const typed = prompt(`스토어 등록정보(${what})를 Google Play 에 올립니다. 검토 뒤 스토어에 반영됩니다. 확인하려면 제품 id(${product})를 입력하세요.`)
    if (typed !== product) return toast('취소했습니다', 'ok')
    opts.confirmed = true
  }
  const r = await post(`/v1/store-listing/${enc(product)}/upload`, opts)
  toast(opts.dry_run ? '라이브 문구와 비교합니다' : '업로드를 시작했습니다', 'ok')
  await render()
  pollDeploy(r.job)
}

// ---- 마케팅 -------------------------------------------------------------------

/* 제품 마케팅 탭 (새, 2026-12-24)
 * 변경 전 정책: 없음. 홍보 콘텐츠는 채팅으로 따로 시켜야 했고 결과는 대화에만 남았다.
 * 변경 후 정책: 채널(블로그·SNS·커뮤니티·숏폼 …)·개수·요청을 골라 '만들기'를 누르면 데몬이 무인 세션으로 콘텐츠를 만든다.
 *   만든 콘텐츠는 이 탭에 쌓이고, 구역마다 복사 단추·이미지·영상 미리보기·받기, 상태(초안·사용함·보관)·고치기·삭제를 둔다.
 *   만드는 동안 5초마다 다시 읽는다(입력 중이거나 창이 떠 있으면 미룬다). 제품 브리프는 접어서 보고 고친다.
 * 변경 이유: 채널을 고르면 실제 제품 기반 콘텐츠가 한 번에 나오고 복사해 바로 쓰게 (소유자 요청 2026-12-24). xita 데스크탑 '마케팅'과 같은 짝.
 * 영향 범위: 제품 화면 '마케팅' 탭, API `/v1/marketing/*`. 게시는 하지 않는다. */
const MK_STATUS = { DRAFT: '초안', USED: '사용함', ARCHIVED: '보관' }
const MK_STATUS_COLOR = { DRAFT: 'var(--blue)', USED: 'var(--green)', ARCHIVED: 'var(--text-3)' }
const MK_RUN = { running: '만드는 중', done: '끝남', failed: '실패', stopped: '멈춤' }
/** 보는 채널·상태 (open = 보관 뺀 전부) 와 마지막으로 읽은 탭 자료 */
const mk = { channel: '', status: 'open', data: {} }
let mkTimer = null

function scheduleMarketingPoll(id, running) {
  clearTimeout(mkTimer)
  if (!running) return
  mkTimer = setTimeout(async () => {
    if (location.hash !== `#/p/${enc(id)}/marketing`) return
    const typing = document.activeElement?.closest?.('#main') && /^(TEXTAREA|INPUT)$/.test(document.activeElement.tagName)
    if (document.getElementById('modal') || typing) return scheduleMarketingPoll(id, true)
    await render()
  }, 5000)
}

const mkChannelLabel = (d, ch) => d.channels.find((c) => c.id === ch)?.label || ch

async function marketingTab(id) {
  const [d, pv] = await Promise.all([get(`/v1/marketing/${enc(id)}`), get('/v1/providers').catch(() => ({ providers: [] }))])
  mk.data[id] = d
  const running = (d.runs || []).find((r) => r.state === 'running')
  scheduleMarketingPoll(id, running)
  return mkMakeCard(id, d, pv, running) + mkRunsCard(id, d) + mkBriefCard(id, d) + mkListCard(id, d)
}

/** 이 기기에서 마지막으로 고른 만들기 모델·추론 (빈 값 = 기본) */
const mkPickKey = 'xita.marketing.pick'
const mkLastPick = () => { try { return JSON.parse(localStorage.getItem(mkPickKey) || '{}') } catch { return {} } }

/* 만들기 모델·추론 (새, 2026-12-24) — 공용 선택기(modelEffortFields)로 고른다. '기본'은 설정 › 섹션별 모델의
 *   '마케팅 콘텐츠' 값, 그것도 없으면 xita 기본 모델이다. 고른 값은 이 기기에 기억해 다음에도 그대로 보인다. */
function mkMakeCard(id, d, pv, running) {
  const picks = d.channels.map((c) => `<label class="pick" title="${esc(c.hint)}"><input type="checkbox" name="channels" value="${esc(c.id)}"><span>${esc(c.label)}</span></label>`).join('')
  const base = pv.default?.provider ? `${pv.default.provider}/${pv.default.model || ''}` : ''
  const modelDefault = d.model?.value ? `기본 · 설정: ${d.model.value}` : `기본 · xita 기본${base ? `: ${base}` : ''}`
  const effortDefault = d.model?.effort ? `기본 · 설정: ${d.model.effort}` : '기본'
  const last = mkLastPick()
  return `<form class="card" data-act="mk-generate" data-product="${esc(id)}">
    <div class="card-head"><h3>콘텐츠 만들기</h3><span class="small muted">실제 제품 기록·화면으로 만들고, 게시는 하지 않습니다</span></div>
    <div class="picks">${picks}</div>
    <div class="row wrap" style="margin-top:12px;gap:12px">
      <label class="small muted">채널마다 <select name="count">${[1, 2, 3].map((n) => `<option value="${n}">${n}개</option>`).join('')}</select></label>
      ${modelEffortFields({ providers: pv, model: last.model || '', effort: last.effort || '', efforts: d.model?.efforts, modelDefault, effortDefault })}
    </div>
    <textarea name="note" rows="2" style="margin-top:8px" placeholder="이번에 강조할 것 (선택) — 예: 연말 이벤트, 새로 넣은 위젯, 대학생 대상"></textarea>
    ${d.has_repo ? '' : '<div class="small warn" style="margin-top:8px">저장소 폴더가 없어 기록과 스토어 문구만으로 만듭니다 — 실제 화면 이미지는 넣기 어렵습니다.</div>'}
    <div class="row" style="margin-top:12px"><span class="small faint">채널을 고르면 글·이미지·영상 초안이 아래에 쌓입니다. 몇 분 걸립니다.</span><span class="spacer"></span>
      <button class="btn primary sm"${running ? ' disabled' : ''}>${running ? '만드는 중…' : '만들기'}</button></div>
  </form>`
}

function mkRunsCard(id, d) {
  const runs = (d.runs || []).slice(0, 3)
  if (!runs.length) return ''
  const row = (r) => {
    const labels = r.channels.map((c) => mkChannelLabel(d, c)).join(' · ')
    const when = r.state === 'running' ? `${ago(r.started_at) || ''} 시작` : ago(r.finished_at) || ''
    const spin = r.state === 'running' ? '<span class="btn sm" style="pointer-events:none"><span class="spin"></span></span>' : ''
    const color = { running: 'var(--blue)', done: 'var(--green)', failed: 'var(--red)', stopped: 'var(--text-3)' }[r.state]
    return `<div class="stack" style="padding:8px 0;border-top:1px solid var(--border)">
      <div class="row wrap">${spin}<span class="chip" style="--c:${color}">${esc(MK_RUN[r.state] || r.state)}</span><b>${esc(labels)}</b>${r.count > 1 ? `<span class="small muted">채널마다 ${r.count}개</span>` : ''}<span class="small muted">${esc(r.model || '기본 모델')}${r.effort ? ` · ${esc(r.effort)}` : ''}</span><span class="small faint">${esc(when)}</span><span class="spacer"></span>
        ${r.session ? `<a class="btn ghost sm" href="#/p/${enc(id)}/chat/${enc(r.session)}">대화 보기</a>` : ''}
        ${r.state === 'running' ? `<button class="btn sm danger" type="button" data-act="mk-cancel" data-product="${esc(id)}" data-run="${esc(r.id)}">멈추기</button>` : ''}</div>
      ${r.note ? `<div class="small muted">요청 · ${esc(r.note)}</div>` : ''}
      ${r.report ? `<details><summary class="small muted">보고 보기</summary><div class="mk-text small" style="margin-top:6px">${esc(r.report)}</div></details>` : ''}
    </div>`
  }
  return `<div class="card section"><div class="card-head"><h3>최근 만들기</h3></div>${runs.map(row).join('')}</div>`
}

function mkBriefCard(id, d) {
  const b = d.brief
  return `<details class="card section"${b ? '' : ' open'}>
    <summary class="row"><b>제품 브리프</b><span class="small muted">${b ? `타깃·확인된 사실·말투 — ${esc(ago(b.updated_at) || '')} 수정` : '아직 없음'}</span></summary>
    <form class="stack" data-act="mk-brief" data-product="${esc(id)}" style="margin-top:10px">
      ${b ? '' : '<div class="small faint">처음 만들 때 AI 가 제품 기록과 저장소에서 확인한 사실로 씁니다. 직접 써 두면 그 내용을 기준으로 만듭니다.</div>'}
      <textarea name="body" rows="12" placeholder="## 한 줄 정의&#10;## 핵심 타깃 (한 명)&#10;## 확인된 사실&#10;## 말투&#10;## 쓰지 않을 주장">${esc(b?.body || '')}</textarea>
      <div class="row"><span class="spacer"></span><button class="btn sm">브리프 저장</button></div>
    </form>
  </details>`
}

function mkListCard(id, d) {
  const items = d.items || []
  const shownStatus = (it) => (mk.status === 'open' ? it.status !== 'ARCHIVED' : mk.status === 'all' || it.status === mk.status)
  const byChannel = (it) => !mk.channel || it.channel === mk.channel
  const list = items.filter((it) => shownStatus(it) && byChannel(it))
  const used = [...new Set(items.map((it) => it.channel))]
  const chans = [['', '전체'], ...d.channels.filter((c) => used.includes(c.id)).map((c) => [c.id, c.label])]
  const seg = (act, pairs, cur) => `<div class="segmented">${pairs.map(([k, l]) => `<button type="button" class="${k === cur ? 'on' : ''}" data-act="${act}" data-v="${esc(k)}">${esc(l)}</button>`).join('')}</div>`
  const head = `<div class="section-head"><h2>콘텐츠 <span class="muted small">${items.length}개</span></h2>
    ${items.length ? seg('mk-channel', chans, mk.channel) + seg('mk-status', [['open', '진행'], ['DRAFT', '초안'], ['USED', '사용함'], ['ARCHIVED', '보관'], ['all', '전체']], mk.status) : ''}</div>`
  if (!items.length) return `<div class="section">${head}<div class="card empty">아직 만든 콘텐츠가 없습니다. 위에서 채널을 고르고 만들기를 누르세요. 채팅에서 "블로그 글 써줘"처럼 시켜도 여기에 쌓입니다.</div></div>`
  const body = list.length ? list.map((it) => mkItem(id, it)).join('') : '<div class="card empty">이 조건에 맞는 콘텐츠가 없습니다.</div>'
  return `<div class="section">${head}<div class="stack-lg">${body}</div></div>`
}

function mkFile(f) {
  const dl = `<button class="btn ghost sm" type="button" data-act="mk-download" data-url="${esc(f.url)}" data-name="${esc(f.name)}">받기</button>`
  if (f.mime.startsWith('image/')) return `<figure class="mk-file"><img class="mk-thumb" data-asset-src="${esc(f.url)}" alt="${esc(f.name)}"><figcaption class="row small"><span class="ellipsis muted">${esc(f.name)}</span><span class="spacer"></span>${dl}</figcaption></figure>`
  if (f.mime.startsWith('video/')) return `<figure class="mk-file mk-file-video"><video class="mk-thumb" controls preload="metadata" data-asset-src="${esc(f.url)}"></video><figcaption class="row small"><span class="ellipsis muted">${esc(f.name)}</span><span class="spacer"></span>${dl}</figcaption></figure>`
  return `<figure class="mk-file"><div class="mk-thumb asset-file">${icon('file', 'icon')}</div><figcaption class="row small"><span class="ellipsis muted">${esc(f.name)}</span><span class="spacer"></span>${dl}</figcaption></figure>`
}

function mkItem(id, it) {
  const attrs = `data-product="${esc(id)}" data-id="${esc(it.id)}"`
  const secs = it.sections.map((s, i) => `<div class="mk-sec">
      <div class="row"><b class="small">${esc(s.title || '본문')}</b><span class="spacer"></span><button class="btn ghost sm" type="button" data-act="mk-copy" ${attrs} data-i="${i}">복사</button></div>
      <div class="mk-text">${esc(s.text)}</div></div>`).join('')
  const next = it.status === 'USED' ? ['DRAFT', '초안으로'] : ['USED', '사용함 표시']
  const shelf = it.status === 'ARCHIVED' ? ['DRAFT', '꺼내기'] : ['ARCHIVED', '보관']
  return `<div class="card mk-item">
    <div class="card-head"><span class="chip" style="--c:var(--purple)">${esc(it.channel_label)}</span><h3>${esc(it.title)}</h3>
      <span class="chip" style="--c:${MK_STATUS_COLOR[it.status] || 'var(--text-3)'}">${esc(MK_STATUS[it.status] || it.status)}</span></div>
    <div class="small muted">${it.angle ? `${esc(it.angle)} · ` : ''}${esc(modified(it.created_at) || '')}${it.used_at ? ` · ${esc(modified(it.used_at))} 사용` : ''}</div>
    ${it.files.length ? `<div class="mk-files">${it.files.map(mkFile).join('')}</div>` : ''}
    <div class="stack" style="margin-top:12px">${secs}</div>
    <div class="row wrap" style="margin-top:12px">
      <button class="btn sm" type="button" data-act="mk-copy" ${attrs} data-i="all">전체 복사</button>
      <button class="btn sm" type="button" data-act="mk-set" ${attrs} data-status="${next[0]}">${next[1]}</button>
      <button class="btn sm" type="button" data-act="mk-set" ${attrs} data-status="${shelf[0]}">${shelf[1]}</button>
      <span class="spacer"></span>
      <button class="btn ghost sm" type="button" data-act="mk-edit" ${attrs}>고치기</button>
      <button class="btn ghost sm danger" type="button" data-act="mk-delete" ${attrs}>삭제</button>
    </div>
  </div>`
}

const mkItemOf = (el) => (mk.data[el.dataset.product]?.items || []).find((x) => x.id === el.dataset.id)

async function mkDownload(url, name) {
  const res = await fetch(url, { headers: { Authorization: `Bearer ${token}` } })
  if (!res.ok) throw new ApiError('파일을 받지 못했습니다')
  const href = URL.createObjectURL(await res.blob())
  const a = Object.assign(document.createElement('a'), { href, download: name })
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(href), 10_000)
}

// ---- 문서 ---------------------------------------------------------------------

const DOC_KIND = { runbook: '운영 문서', playbook: '플레이북', policy: '정책', reference: '참고', 'design-system': '디자인 시스템', spec: '기획서', plan: '기획', ideas: '아이디어', backlog: '백로그', overview: '개요', 'owner-todo': '내 할 일', review: '리뷰', worklog: '작업 기록', guide: '가이드', doc: '문서' }
/* 문서 종류별 아이콘·색 (새, 2026-11-19) — xita 데스크탑 DocsView.kindIcon·kindColor 와 같은 짝 */
const DOC_ICON = { runbook: 'doc', playbook: 'board', policy: 'check', reference: 'clip', 'design-system': 'spark', spec: 'plan', plan: 'plan', ideas: 'spark', backlog: 'inbox', overview: 'board', 'owner-todo': 'tasks', review: 'check', worklog: 'activity', guide: 'doc' }
const DOC_COLOR = { runbook: 'var(--blue)', playbook: 'var(--blue)', policy: 'var(--blue)', reference: 'var(--blue)', 'design-system': 'var(--purple)', spec: 'var(--orange)', plan: 'var(--orange)', ideas: 'var(--orange)', backlog: 'var(--orange)', overview: 'var(--orange)', 'owner-todo': 'var(--green)', review: 'var(--green)', worklog: 'var(--teal)', guide: 'var(--green)' }

/* 문서 목록 (변경, 2026-11-19)
 * 변경 전 정책: 종류별 카드 안에 이름 한 줄만 있었다 — 아이콘·수정일시가 없고 행 구분도 인라인 스타일이었다.
 * 변경 후 정책: 종류 아이콘(제 색) + 이름 + 부제(제품 · 최근 수정일시), 묶음 머리에 개수. 행은 앱과 같은 list-row 패턴.
 *   우클릭 삭제 대상 표식(data-ctx="doc")을 붙인다.
 * 변경 이유: 문서 리스트 디자인 개선·최근 수정일시 표시 (사용자 처리메모 5·2, 2026-11-19). 앱과 웹을 같이 맞춘다.
 * 영향 범위: 문서 목록 표시만. 읽기·이동은 그대로. */
async function docsPage() {
  const [docs, assets] = await Promise.all([get('/v1/portfolio/docs').then((r) => r.docs || []).catch(() => []), libraryAssets()])
  const groups = new Map()
  for (const d of docs) groups.set(d.kind, [...(groups.get(d.kind) || []), d])
  const rows = [...groups].map(([kind, list]) => `<div class="card section"><div class="card-head"><h3>${esc(DOC_KIND[kind] || kind)}</h3><span class="muted small">${list.length}개</span></div>
    <div class="list">${list.map((d) => `<a class="list-row doc-row" data-ctx="doc" data-id="${esc(d.id)}" href="#/docs/${enc(d.id)}">
      <span class="doc-ico" style="--c:${DOC_COLOR[kind] || 'var(--gray)'}">${icon(DOC_ICON[kind] || 'doc', '')}</span>
      <div class="main"><div class="title ellipsis">${esc(d.name)}</div>
        <div class="meta"${stamp(d.updated_at) ? ` title="마지막 수정 ${esc(stamp(d.updated_at))}"` : ''}>${[d.product ? productName(d.product) : '', modifiedLabel(d.updated_at)].filter(Boolean).map(esc).join(' · ') || '&nbsp;'}</div></div></a>`).join('')}</div></div>`).join('')
  const assetCard = assets.length ? `<div class="card section"><div class="card-head"><h3>에셋</h3><span class="muted small">${assets.length}개</span></div>
    <div class="assets">${assets.map(libraryAssetCard).join('')}</div></div>` : ''
  return `<div class="page-head"><div class="titles"><h1>문서</h1><div class="subtitle">앱 포트폴리오 운영 문서와 기획서입니다. 기획에 쓸 가이드와 참고 파일도 여기 올려 둡니다.</div></div>
    <div class="row" style="gap:8px"><button class="btn sm" data-act="guide-new">가이드 올리기</button><button class="btn sm" data-act="asset-upload">에셋 올리기</button><input type="file" multiple hidden data-asset-file></div></div>
    ${rows || assetCard || '<div class="card empty">아직 문서가 없습니다.</div>'}${assetCard}`
}

/* 에셋 카드 (변경, 2026-12-23)
 * 변경 전 정책: 이름·종류·크기만 보이고 지우는 길은 우클릭 메뉴뿐이었다 — 우클릭이 된다는 걸 모르면 지울 수 없었다.
 * 변경 후 정책: 카드 오른쪽 위에 삭제 단추(×)를 둔다. 누르면 확인을 받고 지운다(파일도 함께). 우클릭 메뉴도 그대로다.
 * 변경 이유: 올린 에셋을 눈에 보이는 단추로 지우게 (소유자 요청 2026-12-23).
 * 영향 범위: 문서 화면 에셋 카드. 지우는 동작(확인·API)은 그대로다. */
function libraryAssetCard(a) {
  const src = `/v1/portfolio/assets/${enc(a.id)}/file`
  return `<div class="asset" data-ctx="asset" data-id="${esc(a.id)}" title="${esc(a.name)}">${a.image
    ? `<img class="asset-thumb" data-asset-src="${esc(src)}" alt="">`
    : `<div class="asset-thumb asset-file">${icon('file', 'icon')}</div>`}
    <div class="asset-line"><div class="asset-name ellipsis">${esc(a.name)}</div>
      <button type="button" class="btn ghost sm asset-del" data-act="asset-delete" data-id="${esc(a.id)}" title="에셋 삭제" aria-label="${esc(a.name)} 에셋 삭제">${icon('x', 'icon')}</button></div>
    <div class="small faint">${esc(a.mime || '')}${a.size ? ` · ${fileSize(a.size)}` : ''}</div></div>`
}

/* 문서 한 편 (변경, 2026-12-23)
 * 변경 전 정책: 문서는 읽기만 했다 — 가이드도 이름·본문을 고칠 수 없어 바꾸려면 지우고 다시 올려야 했다.
 * 변경 후 정책: 가이드 문서면 머리줄에 '가이드 수정' 단추를 둔다 — 올리기와 같은 창에 지금 이름·본문을 채워 열고,
 *   저장하면 같은 문서를 고친다(기획이 골라 둔 id 가 그대로다).
 * 변경 이유: 등록해 둔 가이드의 내용·오타를 고칠 수 있게 (소유자 요청 2026-12-23).
 * 영향 범위: 문서 화면의 가이드 한 편. 다른 종류의 문서는 그대로 읽기만 한다. */
async function docPage(id) {
  const { doc } = await get(`/v1/portfolio/docs/${enc(id)}`)
  const edit = doc.kind === 'guide' ? `<button class="btn sm" data-act="guide-edit" data-id="${esc(doc.id)}">가이드 수정</button>` : ''
  return `<div class="page-head" data-ctx="doc" data-id="${esc(doc.id)}"><div class="titles"><h1>${esc(doc.name)}</h1>
      <div class="subtitle"${stamp(doc.updated_at) ? ` title="마지막 수정 ${esc(stamp(doc.updated_at))}"` : ''}>${esc(DOC_KIND[doc.kind] || doc.kind)}${doc.product ? ` · <a href="#/p/${enc(doc.product)}">${esc(productName(doc.product))}</a>` : ''}${doc.updated_at ? ` · ${esc(modifiedLabel(doc.updated_at) || '')}` : ''}</div></div>
    <div class="row" style="gap:8px">${edit}<a class="btn sm" href="#/docs">목록</a></div></div>
    <div class="card"><div class="msg assistant" style="max-width:none">${renderMd(doc.body || '', { preview: false, diagrams: true })}</div></div>`
}

// ---- 가이드·에셋 보관소 ---------------------------------------------------------------

/* 가이드·에셋 (새, 2026-12-21)
 * 변경 전 정책: 문서 화면은 읽기만 했고 새 기획은 아이디어·모델·첨부로만 시작했다. 기획마다 가이드를 다시 첨부해야 했고
 *   첨부는 그 한 번의 AI 호출에만 들어갔다. 작업 폴더를 정하는 칸도 없었다.
 * 변경 후 정책: 문서 화면에서 가이드(글 파일·직접 쓰기)와 에셋(파일)을 올려 둔다. 새 기획 폼에서 가이드·에셋을 고르고
 *   작업 폴더를 적는다 — 가이드는 그 기획의 모든 단계 AI 호출에, 에셋 그림도 매 단계에 실려 간다. 확정하면 작업 폴더가
 *   제품의 저장소 폴더로 등록되고 '채팅 시작'으로 그 폴더에서 바로 채팅을 연다.
 * 변경 이유: 반복되는 지침을 매번 첨부하지 않게 (소유자 2026-12-21).
 * 영향 범위: xita 웹 문서·기획 화면. API 는 `/v1/portfolio/guides`·`/v1/portfolio/assets`·`/v1/plans/{id}/setup`. */

const libraryGuides = async () => (await get('/v1/portfolio/guides').catch(() => ({ guides: [] }))).guides || []
const libraryAssets = async () => (await get('/v1/portfolio/assets').catch(() => ({ assets: [] }))).assets || []

/* 에셋 미리보기 — `<img>` 는 토큰 헤더를 못 붙이므로 토큰으로 받아 화면용 주소(object URL)로 붙인다.
 *   만든 주소는 화면이 다시 그려질 때(`releaseFileURLs`) 푼다. */
const fileURLs = new Set()
function releaseFileURLs() {
  for (const u of fileURLs) URL.revokeObjectURL(u)
  fileURLs.clear()
}
async function fileURL(path) {
  try {
    const res = await fetch(path, { headers: { Authorization: `Bearer ${token}` } })
    if (!res.ok) return null
    const url = URL.createObjectURL(await res.blob())
    fileURLs.add(url)
    return url
  } catch {
    return null
  }
}
/** 화면의 에셋 미리보기(`[data-asset-src]`)에 파일을 채운다 — 화면을 그린 뒤 부른다. 영상(마케팅 첨부)도 같은 길 */
async function hydrateAssetThumbs() {
  for (const img of document.querySelectorAll('img[data-asset-src], video[data-asset-src]')) {
    const url = await fileURL(img.dataset.assetSrc)
    if (url) img.src = url
    img.removeAttribute('data-asset-src')
  }
}

function guidePicks(guides) {
  return guides.length
    ? `<div class="picks">${guides.map((g) => `<label class="pick"><input type="checkbox" name="guides" value="${esc(g.id)}"><span>${esc(g.name)}</span></label>`).join('')}</div>`
    : '<div class="small faint">올린 가이드가 없습니다 — 문서 화면에서 올려 두면 여기서 고릅니다.</div>'
}
function assetPicks(assets) {
  return assets.length
    ? `<div class="picks">${assets.map((a) => `<label class="pick" title="${esc(a.name)}"><input type="checkbox" name="assets" value="${esc(a.id)}">${a.image
      ? `<img class="pick-thumb" data-asset-src="${esc(`/v1/portfolio/assets/${enc(a.id)}/file`)}" alt="">`
      : icon('file', 'icon')}<span class="ellipsis">${esc(a.name)}</span></label>`).join('')}</div>`
    : '<div class="small faint">올린 에셋이 없습니다 — 문서 화면에서 올려 두면 여기서 고릅니다.</div>'
}

/* 가이드 올리기·수정 창 — 이름과 본문을 직접 쓰거나 글 파일(.md·.txt)을 고른다. 파일을 고르면 비어 있는 칸만 채운다.
 * `g` 를 주면 수정이다(지금 이름·본문을 채우고 같은 문서를 고친다) — 모달·파일 불러오기는 올리기와 같다. */
function openGuideModal(g) {
  const editing = !!g
  openModal(`<form data-act="guide-save">
    <div class="card-head"><h3>${editing ? '가이드 수정' : '가이드 올리기'}</h3><button type="button" class="btn ghost sm" data-close>취소</button></div>
    ${editing ? `<input type="hidden" name="guide_id" value="${esc(g.id)}">` : ''}
    <div class="field"><label>이름</label><input name="name" placeholder="예: 게임 개발 가이드" required autocomplete="off" value="${editing ? esc(g.name) : ''}"></div>
    <div class="field" style="margin-top:10px"><label>본문 (마크다운) <span class="faint">— 기획 AI 가 매 단계 따르는 지침</span></label>
      <textarea name="body" rows="12" required style="font-family:var(--mono, ui-monospace, monospace)">${editing ? esc(g.body || '') : ''}</textarea></div>
    <div class="row" style="gap:8px;margin-top:10px"><button type="button" class="btn ghost sm" data-act="guide-pick">글 파일에서 불러오기</button><input type="file" hidden data-guide-file accept=".md,.markdown,.txt,text/plain,text/markdown">
      <span class="small faint">불러온 파일이 이름·본문 칸을 채웁니다 (이미 쓴 칸은 두고)</span></div>
    <div class="row" style="margin-top:14px"><span class="spacer"></span><button class="btn primary">${editing ? '저장' : '올리기'}</button></div></form>`)
}

async function saveGuide(f) {
  const id = f.elements.guide_id?.value || ''
  const name = f.elements.name.value.trim()
  const body = f.elements.body.value.trim()
  if (!name || !body) return
  const r = id ? await post(`/v1/portfolio/guides/${enc(id)}`, { name, body }) : await post('/v1/portfolio/guides', { name, body })
  closeModal()
  toast(id ? `'${r.guide?.name || name}' 가이드를 고쳤습니다` : `'${r.guide?.name || name}' 가이드를 올렸습니다`, 'ok')
  if (!location.hash.startsWith('#/docs')) location.hash = '#/docs'
  else await render()
}

async function uploadAssets(files) {
  if (!files.length) return
  let done = 0
  for (const file of files) {
    if (file.size > 8 * 1024 * 1024) {
      toast(`${file.name} 은 8MB 보다 커서 올리지 않았습니다`, 'error')
      continue
    }
    const dataUrl = await new Promise((ok, fail) => {
      const r = new FileReader()
      r.onload = () => ok(String(r.result))
      r.onerror = () => fail(new Error(`${file.name} 을 읽지 못했습니다`))
      r.readAsDataURL(file)
    })
    await post('/v1/portfolio/assets', { name: file.name, data_url: dataUrl })
    done++
  }
  if (done) {
    toast(done === 1 ? '에셋을 올렸습니다' : `에셋 ${done}개를 올렸습니다`, 'ok')
    await render()
  }
}

async function deleteAsset(id) {
  const a = (await libraryAssets()).find((x) => x.id === id)
  if (!confirm(`'${a?.name || id}' 에셋을 삭제할까요? 파일도 삭제됩니다.`)) return
  await post(`/v1/portfolio/assets/${enc(id)}/delete`)
  toast('에셋을 삭제했습니다', 'ok')
  await render()
}

// ---- 기획 첨부 --------------------------------------------------------------------

/* 기획 첨부
 * 변경 전 정책: 기획 위저드 입력은 글뿐이었다.
 * 변경 후 정책: 파일 첨부 버튼·붙여넣기로 `[Image #n]`, `[File #n:이름]`, `[Paste #n +N lines]` 표시를 입력에 넣고, 보낼 때 표시가 남은 첨부만 함께 보낸다
 *   (xita cli 입력과 같은 규칙: 표시를 지우면 첨부도 빠진다). 두 줄 이상 붙여넣으면 표시로 접는다.
 * 변경 이유: 옛 저장소 기획 위저드 첨부(a6e4065)를 옮긴다 (포트폴리오 도구 이식, 2026-11-06).
 * 영향 범위: 기획 위저드의 새 기획·답하기 입력. 첨부 원문은 AI 호출에만 쓰이고 기획 파일에 남지 않는다. */
const planAttach = { items: [], next: 0, max: 8 }

function insertAtCursor(ta, text) {
  const start = ta.selectionStart ?? ta.value.length
  const end = ta.selectionEnd ?? start
  ta.value = ta.value.slice(0, start) + text + ta.value.slice(end)
  ta.selectionStart = ta.selectionEnd = start + text.length
  ta.focus()
}

function planAddAttachment(token, body, ta) {
  planAttach.items.push({ token, body })
  insertAtCursor(ta, `${token} `)
}

async function planAttachFile(file, ta) {
  if (planAttach.items.length >= planAttach.max) throw new ApiError(`첨부는 한 번에 ${planAttach.max}개까지입니다`)
  const n = ++planAttach.next
  if (file.type.startsWith('image/')) {
    const dataUrl = await new Promise((ok, fail) => {
      const r = new FileReader()
      r.onload = () => ok(String(r.result))
      r.onerror = () => fail(new Error(`${file.name} 을 읽지 못했습니다`))
      r.readAsDataURL(file)
    })
    planAddAttachment(`[Image #${n}]`, { kind: 'image', data_url: dataUrl }, ta)
    return
  }
  const content = await file.text()
  if (content.includes('\u0000')) throw new ApiError(`${file.name} 은 글 파일이 아닙니다`)
  planAddAttachment(`[File #${n}:${file.name}]`, { kind: 'text', name: file.name, content }, ta)
}

function planPaste(ev) {
  const ta = ev.target
  const images = [...(ev.clipboardData?.files || [])].filter((f) => f.type.startsWith('image/'))
  if (images.length) {
    ev.preventDefault()
    images.forEach((f) => guard(() => planAttachFile(f, ta)))
    return
  }
  const text = (ev.clipboardData?.getData('text') || '').replace(/\r\n/g, '\n').replace(/\n+$/, '')
  if (!text.includes('\n') || planAttach.items.length >= planAttach.max) return
  ev.preventDefault()
  const n = ++planAttach.next
  planAddAttachment(`[Paste #${n} +${text.split('\n').length} lines]`, { kind: 'text', content: text }, ta)
}

/** 입력에 표시가 남아 있는 첨부만 꺼낸다 */
function planTakeAttachments(text) {
  const kept = planAttach.items.filter((a) => text.includes(a.token)).map((a) => a.body)
  planAttach.items = []
  return kept
}

function planAttachButton() {
  return `<button class="btn ghost sm" type="button" data-act="plan-attach" title="파일·그림 첨부 (붙여넣기도 됩니다)">첨부</button><input type="file" multiple hidden data-plan-file>`
}

// ---- 기획 위저드 -----------------------------------------------------------------
/* 목록 행·카드 간격·대화 말풍선·기획서 보기 정리 (2026-11-16) — 행은 inline style 대신 공용 .list-row(마지막 행 구분선·행 높이 통일),
 * 목록 카드에 .section(28px) 을 붙여 '새 기획' 카드와 붙어 있던 것을 뗀다(다른 화면과 같은 규칙),
 * 내 말은 채팅과 같은 .msg-body 말풍선, AI 질문은 줄바꿈 그대로(.plan-chat pre-wrap), 기획서는 .plan-doc(고정폭 글꼴). */

async function planListPage() {
  const r = await get('/v1/plans')
  const rows = r.plans || []
  const pv = await get('/v1/providers').catch(() => ({ providers: [] }))
  const def = pv.default || {}
  const defLabel = def.provider ? `${def.provider} · ${def.model || ''}` : '설정 없음'
  const [guides, assets] = await Promise.all([libraryGuides(), libraryAssets()])
  // 공용 선택기 (2026-12-24)
  const modelOpts = modelOptions({ groups: modelGroups(pv), defaultLabel: `기본 모델 (${defLabel})` })
  const effortOpts = effortOptions()
  return `<div class="page-head"><div class="titles"><h1>기획</h1><div class="subtitle">아이디어 한 줄로 시작해 단계별로 기획을 완성합니다. 확정하면 제품·마일스톤·할 일이 만들어집니다.</div></div></div>
    <form class="card section" data-act="plan-new"><div class="card-head"><h3>새 기획</h3></div>
      <textarea name="idea" rows="2" data-plan-input placeholder="예: 버스 도착 시간을 위젯으로 알려 주는 앱"></textarea>
      <div class="form-grid" style="margin-top:8px">
        <div class="field"><label>모델</label><select name="model">${modelOpts}</select></div>
        <div class="field"><label>추론 (effort)</label><select name="effort">${effortOpts}</select></div>
      </div>
      <div class="field" style="margin-top:10px"><label>가이드 <span class="faint">— 기획 내내 따르는 지침 (문서 화면에서 올려 둔 것)</span></label>${guidePicks(guides)}</div>
      <div class="field" style="margin-top:10px"><label>참고 에셋 <span class="faint">— 그림은 매 단계 AI 에 함께 보입니다</span></label>${assetPicks(assets)}</div>
      <div class="field" style="margin-top:10px"><label>작업 폴더 <span class="faint">— 이 맥의 경로 (선택)</span></label>
        <input name="workdir" placeholder="~/workspace/my-app" autocomplete="off">
        <div class="small faint">확정하면 이 폴더를 만들고(없을 때) 제품의 저장소 폴더로 등록합니다. 비워 두면 제품만 만듭니다.</div></div>
      <div class="row" style="margin-top:8px">${planAttachButton()}<span class="spacer"></span><button class="btn primary sm">기획 시작</button></div></form>
    ${rows.length ? `<div class="card section">${rows.map((p) => `<a class="list-row link" href="#/plan/${enc(p.id)}">
      <div class="main"><div class="title">${esc(p.name)}</div><div class="meta">${esc(p.stage + 1)}/${esc(p.stages)} ${esc(p.stage_title || '')}</div></div>
      ${chip(String(p.status).toUpperCase())}<span class="small faint"${stamp(p.updated_at) ? ` title="마지막 수정 ${esc(stamp(p.updated_at))}"` : ''}>${esc(modified(p.updated_at) || '')}</span></a>`).join('')}</div>` : '<div class="card section empty">아직 기획이 없습니다.</div>'}`
}

function planMsg(m) {
  const opts = (m.options || []).map((o) => `<button class="btn sm" data-act="plan-say" data-text="${esc(o)}">${esc(o)}</button>`).join('')
  return `<div class="msg ${m.role === 'user' ? 'user' : 'assistant'}">${m.role === 'user' ? `<div class="msg-body">${esc(m.content)}</div>` : esc(m.content)}${m.role === 'assistant' && m.source ? `<div class="small faint" style="margin-top:4px">${esc(m.source === 'rule' ? '기본 질문' : m.source)}</div>` : ''}</div>
    ${opts ? `<div class="row wrap" style="gap:6px">${opts}</div>` : ''}`
}

async function planPage(id) {
  const v = await get(`/v1/plans/${enc(id)}`)
  const p = v.plan
  const drafting = p.status === 'drafting'
  const stage = v.stages[p.stage] || {}
  const msgs = p.messages.filter((m) => m.stage === stage.key)
  /* 현재 진행 모델 표시 + 중간 변경 (새, 2026-11-27) — 고른 모델이 있으면 그것, 없으면 마지막 답의 실제 모델.
   * 작성 중에는 모델·추론 피커로 바꿀 수 있다(다음 답부터 적용). 확정·중단 뒤에는 읽기 전용 표시. */
  const pv = drafting ? await get('/v1/providers').catch(() => ({ providers: [] })) : { providers: [] }
  const lastSrc = [...p.messages].reverse().find((m) => m.role === 'assistant' && m.source && m.source !== 'rule')?.source
  const curModel = p.provider ? (p.model ? `${p.provider}/${p.model}` : p.provider) : (lastSrc || '자동 선택')
  const curSel = p.provider && p.model ? `${p.provider}/${p.model}` : ''
  // 공용 선택기 (2026-12-24) — 기본 줄은 '자동 (지금 모델)', 추론 기본 줄은 '추론 기본'
  const modelOpts = modelOptions({ groups: modelGroups(pv), value: curSel, defaultLabel: `자동 (${curModel})` })
  const effortOpts = effortOptions({ value: p.effort || '', defaultLabel: '추론 기본' })
  /* 이 기획이 고른 가이드·에셋 이름 (새, 2026-12-21) — 고른 것이 있을 때만 읽는다 */
  const [guideNames, assetNames] = await Promise.all([
    p.guides?.length ? libraryGuides().then((g) => p.guides.map((id) => g.find((x) => x.id === id)?.name || id)) : [],
    p.assets?.length ? libraryAssets().then((a) => p.assets.map((id) => a.find((x) => x.id === id)?.name || id)) : [],
  ])
  const libLine = [guideNames.length ? `가이드: ${guideNames.join(', ')}` : '', assetNames.length ? `에셋: ${assetNames.join(', ')}` : ''].filter(Boolean).join(' · ')
  /* 확정 때 제품이 들어갈 그룹(포트폴리오) 선택 (새, 2026-11-27) — 기본 기타, 기존 그룹·직접 입력 */
  const pfGroups = [...new Set((state.portfolio?.products || []).map((x) => String(x.portfolio || '').trim()).filter(Boolean))].sort()
  const pfCur = String(p.portfolio || '')
  const pfOpts = pfGroups.map((g) => `<option value="${esc(g)}"${pfCur === g ? ' selected' : ''}>${esc(g)}</option>`).join('')
  const portfolioCtl = drafting
    ? `<span class="plan-portfolio-picker" data-id="${esc(id)}" title="확정하면 제품이 이 그룹에 들어갑니다"><select data-kind="portfolio"><option value="">기타</option>${pfOpts}<option value="__new__">새 그룹…</option></select></span>`
    : ''
  /* 작업 폴더 (새, 2026-12-21) — 작성 중에는 칸으로 고치면 바로 저장되고(/setup), 확정하면 제품의 저장소 폴더로 등록된다 */
  const workdirCtl = drafting
    ? `<span class="plan-workdir" data-id="${esc(id)}" data-saved="${esc(p.workdir || '')}" title="확정하면 이 폴더를 만들고(없을 때) 제품의 저장소 폴더로 등록합니다"><input data-kind="workdir" value="${esc(p.workdir || '')}" placeholder="작업 폴더: ~/workspace/my-app" autocomplete="off" aria-label="작업 폴더"></span>`
    : p.workdir
      ? `<span class="small faint ellipsis" style="max-width:320px" title="${esc(p.workdir)}">${esc(p.workdir)}</span>`
      : ''
  const modelCtl = drafting
    ? `<span class="plan-model-picker" data-id="${esc(id)}"><select data-kind="model" title="기획 진행 모델">${modelOpts}</select><select data-kind="effort" title="추론 강도">${effortOpts}</select></span>`
    : `<span class="small faint">모델 ${esc(curModel)}${p.effort ? ' · ' + esc(p.effort) : ''}</span>`
  return `<div class="page-head"><div class="titles"><h1>${esc(v.name)}</h1><div class="subtitle">${chip(String(p.status).toUpperCase())} ${p.product ? `<a href="#/p/${enc(p.product)}">만든 제품 보기</a>${p.workdir ? ` · <a href="#/p/${enc(p.product)}/chat">채팅 시작</a>` : ''}` : ''}</div>${libLine ? `<div class="small faint">${esc(libLine)}</div>` : ''}</div>
    <div class="row" style="gap:8px;align-items:center;flex-wrap:wrap">${modelCtl}${portfolioCtl}${workdirCtl}${drafting ? `<button class="btn danger sm" data-act="plan-abandon" data-id="${esc(id)}">중단</button>` : ''}</div></div>
    <div class="tabs">${v.stages.map((s, i) => `<button class="${i === p.stage ? 'on' : ''}"${drafting ? ` data-act="plan-stage" data-id="${esc(id)}" data-to="${esc(s.key)}"` : ' disabled'}>${i + 1}. ${esc(s.title)}${p.ready?.[s.key] ? ' ✓' : ''}</button>`).join('')}</div>
    <div class="grid-2">
      <div class="card"><div class="card-head"><h3>${esc(stage.title || '')}</h3><span class="small faint">단계 ${p.stage + 1}/${v.stages.length}</span></div>
        <div id="plan-chat" class="plan-chat">${msgs.map(planMsg).join('') || '<div class="empty">아직 대화가 없습니다.</div>'}</div>
        ${drafting ? `<form data-act="plan-turn" data-id="${esc(id)}" style="margin-top:12px"><textarea name="message" rows="2" data-plan-input placeholder="답하기"></textarea>
          <div class="row" style="margin-top:8px">
            ${planAttachButton()}
            <button class="btn sm" type="button" data-act="plan-stage" data-id="${esc(id)}" data-to="prev"${p.stage === 0 ? ' disabled' : ''}>이전 단계</button>
            <button class="btn sm" type="button" data-act="plan-stage" data-id="${esc(id)}" data-to="next"${p.stage >= v.stages.length - 1 ? ' disabled' : ''}>다음 단계</button>
            <span class="spacer"></span><button class="btn primary sm">보내기</button></div>
          <div class="small faint" style="margin-top:4px">Return 줄바꿈 · ⌘/Ctrl+Return 보내기</div></form>` : ''}
      </div>
      <div class="card"><div class="card-head"><h3>기획서</h3>${drafting ? `<button class="btn primary sm" data-act="plan-confirm" data-id="${esc(id)}"${v.problems.length ? ' disabled' : ''}>확정</button>` : ''}</div>
        ${v.problems.length && drafting ? `<div class="small down" style="margin-bottom:8px">확정하려면: ${v.problems.map(esc).join(' · ')}</div>` : ''}
        ${v.gaps.length && drafting ? `<div class="small warn" style="margin-bottom:8px">비어 있는 단계: ${v.gaps.map(esc).join(' · ')}</div>` : ''}
        <pre class="plan-doc">${esc(v.markdown)}</pre></div>
    </div>`
}

function scrollPlan() {
  const c = document.getElementById('plan-chat')
  if (c) c.scrollTop = c.scrollHeight
}

async function planCall(id, path, body, busy) {
  planBusy(true, busy)
  try {
    await post(`/v1/plans/${enc(id)}/${path}`, body)
    await render()
  } finally {
    planBusy(false)
  }
}

/* 기획 처리 중 프로그레스 (새, 2026-11-27) — 채팅 맨 끝에 '생각 중' 세 점을 띄우고 입력·단추를 잠가 겹쳐 보내기를 막는다.
 * 변경 전 정책: 처리 중 토스트만 잠깐 떴고 입력·단추가 열려 있어, AI 가 답하는 동안 또 보낼 수 있었다.
 * 변경 후 정책: 처리 동안 채팅에 '생각 중' 표시 + 입력·보기·단계·확정 잠금. render() 가 화면을 다시 그리면 사라지고, 실패해도 finally 가 되돌린다.
 * 영향 범위: 기획 상세의 turn·stage 명령. 확정·중단은 각자 확인을 거친다. */
function planBusy(on, label) {
  document.querySelectorAll('form[data-act="plan-turn"] textarea, form[data-act="plan-turn"] button, .plan-chat [data-act="plan-say"], .tabs [data-act="plan-stage"], [data-act="plan-confirm"]').forEach((el) => { el.disabled = on })
  const chat = document.getElementById('plan-chat')
  let think = document.getElementById('plan-thinking')
  if (on) {
    if (!think && chat) {
      think = document.createElement('div')
      think.id = 'plan-thinking'
      think.className = 'msg assistant plan-thinking'
      think.innerHTML = `<span class="ws-dots"><i></i><i></i><i></i></span><span>${esc(label || 'AI가 답변을 준비 중…')}</span>`
      chat.appendChild(think)
      chat.scrollTop = chat.scrollHeight
    }
  } else {
    think?.remove()
  }
}

/* 기획 진행 중 모델·추론 변경 (새, 2026-11-27) — 피커에서 고르면 /model 로 보내 다음 답부터 적용. */
async function planModelChange(id, provider, model, effort) {
  await post(`/v1/plans/${enc(id)}/model`, { provider, model, effort })
  toast('기획 모델을 바꿨습니다 — 다음 답부터 적용됩니다', 'ok')
  await render()
}

// ---- 토스트 -----------------------------------------------------------------

function toast(msg, kind = 'ok', link) {
  const t = document.createElement('div')
  t.className = `toast ${kind}`
  t.textContent = msg
  if (link) {
    const a = Object.assign(document.createElement('a'), { href: link.href, textContent: link.label, className: 'toast-link' })
    t.appendChild(a)
  }
  $('#toasts').appendChild(t)
  setTimeout(() => t.remove(), kind === 'error' ? 7000 : link ? 6000 : 2600)
}

/* 글 복사 (변경, 2026-11-17)
 * 변경 전 정책: navigator.clipboard.writeText 를 바로 불렀다 — 원격 주소(http://IP)는 비보안 컨텍스트라
 *   navigator.clipboard 가 없어 동기 TypeError 가 나고 복사 단추가 아무 반응도 안 했다(localhost 는 보안 컨텍스트라 동작).
 * 변경 후 정책: clipboard API 가 있으면 쓰고, 없거나 실패하면 임시 textarea + document.execCommand('copy') 로 복사한다.
 *   둘 다 실패하면 false — 부르는 쪽이 prompt 로 최후 안내한다.
 * 변경 이유: 웹 코드블록 복사 단추가 동작 안 함 (소유자 2026-11-17).
 * 영향 범위: 웹의 모든 복사 단추(코드블록·줄·대화·오류·도구 결과·경로·원격 주소). 앱은 NSPasteboard 라 무관. */
async function copyText(text) {
  try {
    if (navigator.clipboard?.writeText) { await navigator.clipboard.writeText(text); return true }
  } catch {}
  const ta = Object.assign(document.createElement('textarea'), { value: text, readOnly: true })
  ta.style.cssText = 'position:fixed;left:-9999px;top:0;opacity:0'
  document.body.appendChild(ta)
  ta.focus()
  ta.select()
  ta.setSelectionRange(0, text.length)
  let ok = false
  try { ok = document.execCommand('copy') } catch {}
  ta.remove()
  return ok
}

/* 작업 실행 제한 안내를 우리 말로 (새, 2026-11-19, C6)
 * 변경 전 정책: 데몬이 주는 영어 문장을 그대로 toast 로 보였다("too many running work sessions").
 * 변경 후 정책: 실행 제한 두 가지를 한국어로 바꾸고 무엇을 하면 되는지 알려 준다. 그 밖 오류는 그대로.
 * 변경 이유: 같은 폴더에서 작업이 겹쳐 막혔을 때 이유와 다음 행동을 알아야 한다 (분석 C6).
 * 영향 범위: 화면 오류 문구만. 데몬 응답·로그는 그대로다. */
function runLimitNote(msg) {
  const m = /^another work session is already running in this folder \((.+)\)$/.exec(msg || '')
  if (m) return `이 폴더에서는 이미 다른 작업이 돌고 있습니다 (${m[1]}) — 그 작업이 끝나면 다시 시작하세요`
  if (msg === 'too many running work sessions') return '동시에 돌릴 수 있는 작업 수를 넘었습니다 — 하나를 끝내고 다시 시작하세요'
  return null
}

async function guard(fn) {
  try { await fn() } catch (e) { toast(runLimitNote(e?.message) || e?.message || String(e), 'error') }
}

async function reloadAndRender(withPortfolio = false) {
  await loadWorkspace()
  // 자동 정리·수집 뒤엔 보고함(새 기록·제안)도 다시 읽는다
  if (withPortfolio) await Promise.all([loadPortfolio().catch((e) => toast(e.message, 'error')), loadAutopilot(), loadDesk().catch(() => {})])
  await render()
}

// ---- 동작 -------------------------------------------------------------------

const actions = {
  async 'approval-approve'(el) {
    const prod = el.dataset.action === 'deploy' && el.dataset.track === 'production'
    const listing = el.dataset.action === 'store.listing'
    if (!confirm(prod ? '프로덕션 배포를 승인합니다. 지금 빌드하고 Play 에 초안으로 올립니다.' : listing ? '스토어 등록정보 업로드를 승인합니다. 검토 뒤 스토어에 반영됩니다.' : '승인하면 바로 실행합니다.')) return
    await decideApproval(el.dataset.id, 'approve')
  },
  async 'listing-dry'(el) {
    await startListing(el.dataset.product, { dry_run: true, no_images: $('#listing-no-images')?.checked ?? false })
  },
  async 'listing-upload'(el) {
    await startListing(el.dataset.product, { dry_run: false, no_images: $('#listing-no-images')?.checked ?? false })
  },
  'mk-channel'(el) { mk.channel = el.dataset.v; render() },
  'mk-status'(el) { mk.status = el.dataset.v; render() },
  async 'mk-copy'(el) {
    const it = mkItemOf(el)
    if (!it) return
    const text = el.dataset.i === 'all' ? it.body : it.sections[Number(el.dataset.i)]?.text || ''
    const ok = await copyText(text)
    if (ok) toast('복사했습니다', 'ok')
    else prompt('복사하세요', text)
  },
  async 'mk-set'(el) {
    await put(`/v1/marketing/${enc(el.dataset.product)}/items/${enc(el.dataset.id)}`, { status: el.dataset.status })
    toast(el.dataset.status === 'USED' ? '사용함으로 표시했습니다' : el.dataset.status === 'ARCHIVED' ? '보관했습니다' : '초안으로 돌렸습니다', 'ok')
    await render()
  },
  'mk-edit'(el) {
    const it = mkItemOf(el)
    if (!it) return
    openModal(`<form class="stack" data-act="mk-edit" data-product="${esc(el.dataset.product)}" data-id="${esc(it.id)}" style="min-width:min(720px,90vw)">
      <h3>${esc(it.channel_label)} 콘텐츠 고치기</h3>
      <label class="small muted">제목</label><input name="title" value="${esc(it.title)}">
      <label class="small muted">본문 — '## ' 로 시작하는 줄이 복사 구역의 제목이 됩니다</label><textarea name="body" rows="22">${esc(it.body)}</textarea>
      <div class="row"><span class="spacer"></span><button class="btn sm" type="button" data-close>취소</button><button class="btn primary sm">저장</button></div>
    </form>`)
  },
  async 'mk-delete'(el) {
    const it = mkItemOf(el)
    if (!confirm(`'${it?.title || el.dataset.id}' 콘텐츠를 삭제할까요? 첨부한 이미지·영상도 삭제됩니다.`)) return
    await post(`/v1/marketing/${enc(el.dataset.product)}/items/${enc(el.dataset.id)}/delete`)
    toast('삭제했습니다', 'ok')
    await render()
  },
  async 'mk-cancel'(el) {
    if (!confirm('콘텐츠 만들기를 멈출까요? 이미 저장한 콘텐츠는 남습니다.')) return
    await post(`/v1/marketing/${enc(el.dataset.product)}/runs/${enc(el.dataset.run)}/cancel`)
    toast('멈추라고 했습니다', 'ok')
    setTimeout(render, 1500)
  },
  async 'mk-download'(el) { await mkDownload(el.dataset.url, el.dataset.name) },
  'plan-attach'(el) { el.parentElement.querySelector('input[data-plan-file]')?.click() },
  'guide-new'() { openGuideModal() },
  async 'guide-edit'(el) {
    const { doc } = await get(`/v1/portfolio/docs/${enc(el.dataset.id)}`)
    openGuideModal({ id: doc.id, name: doc.name, body: doc.body || '' })
  },
  'guide-pick'(el) { el.parentElement.querySelector('input[data-guide-file]')?.click() },
  'asset-upload'(el) { el.closest('.page-head')?.querySelector('input[data-asset-file]')?.click() },
  'asset-delete'(el) { return deleteAsset(el.dataset.id) },
  async 'sync-all'() {
    if (!confirm('모든 앱 저장소를 git pull --ff-only 로 당기고 스토어 정보를 다시 모읍니다. 커밋 수로 정해지는 빌드 번호가 그만큼 오릅니다.')) return
    await post('/v1/portfolio/sync')
    if (/^#\/activity(\/commits.*)?$/.test(route())) await render()
    else location.hash = '#/activity'
  },
  async 'approval-reject'(el) { await decideApproval(el.dataset.id, 'reject') },
  async 'deploy-notes'(el) {
    const f = el.closest('form')
    const o = deployOpts(f)
    if (!o.notes && !o.notes_en && !o.notes_ja) throw new ApiError('바꿀 출시 노트를 적으세요')
    await startDeploy(el.dataset.product, { ...o, notes_only: true, bump: false, submit: false })
  },
  async 'deploy-dry'(el) {
    const f = el.closest('form')
    await startDeploy(el.dataset.product, { ...deployOpts(f), dry_run: true, bump: false })
  },
  async 'plan-stage'(el) { await planCall(el.dataset.id, 'stage', { to: el.dataset.to }, 'AI 가 다음 질문을 준비합니다…') },
  async 'plan-say'(el) {
    const id = route().split('/')[2]
    if (id) await planCall(decodeURIComponent(id), 'turn', { message: el.dataset.text })
  },
  async 'plan-abandon'(el) {
    if (!confirm('이 기획을 중단할까요? (파일은 남습니다)')) return
    await planCall(el.dataset.id, 'abandon', {})
  },
  async 'plan-confirm'(el) {
    if (!confirm('확정하면 제품·기획서·마일스톤·할 일을 만듭니다. 확정할까요?')) return
    // 고른 그룹(포트폴리오) — 새 그룹이면 이름을 물어본다. 없으면 기타
    let portfolio = document.querySelector(`.plan-portfolio-picker[data-id="${el.dataset.id}"] select[data-kind="portfolio"]`)?.value || ''
    if (portfolio === '__new__') {
      portfolio = (prompt('새 그룹 이름을 적어 주세요') || '').trim()
    }
    // 작업 폴더 (2026-12-21) — 칸에 남아 있으면 그것을 확정에 싣는다 (칸을 고치면 이미 /setup 으로 저장되지만 방어)
    const workdir = document.querySelector(`.plan-workdir[data-id="${el.dataset.id}"] input`)?.value.trim() || ''
    await post(`/v1/plans/${enc(el.dataset.id)}/confirm`, { portfolio, workdir })
    toast('기획을 확정하고 제품을 만들었습니다', 'ok')
    await reloadAndRender(true)
  },
  // 제품 정보: 지금 있는 묶음에서 고르기
  'pick-group'(el) {
    const input = el.closest('form')?.elements?.portfolio
    if (input) input.value = el.dataset.group
  },
  /* 사이드바에서 제품을 다른 그룹으로 이동 (새, 2026-11-27) — 빈 값 = 기타 */
  async 'move-product'(el) {
    const id = el.dataset.id
    const groups = [...new Set((state.portfolio?.products || []).map((x) => String(x.portfolio || '').trim()).filter(Boolean))].sort()
    const cur = String((state.portfolio?.products || []).find((x) => x.id === id)?.portfolio || '')
    const hint = groups.length ? `지금 그룹: ${groups.join(', ')}` : '아직 그룹이 없습니다'
    const g = prompt(`'${productName(id)}'을(를) 옮길 그룹 이름을 적어 주세요.\n${hint}\n(비우면 기타로 이동)`, cur)
    if (g === null) return
    await applyOp('product', id, 'update_field', { portfolio: g.trim() })
    toast('그룹을 옮겼습니다', 'ok')
    await reloadAndRender(true)
  },
  async refresh() {
    state.refreshing = true
    render()
    try {
      state.portfolio = await post('/v1/portfolio/refresh')
      await loadWorkspace()
      toast('새로 수집했습니다', 'ok')
    } finally {
      state.refreshing = false
      render()
    }
  },
  // AI 사용량: 데몬 캐시를 건너뛰고 다시 읽는다. 실패하면 마지막 값은 그대로 두고 알림만
  async 'usage-refresh'() {
    state.usageBusy = true
    paintUsage()
    try {
      if (!(await loadUsage(true))) throw new Error(state.usageError || '사용량을 불러오지 못했습니다')
    } finally {
      state.usageBusy = false
      paintUsage()
    }
  },
  async analyze(el) {
    const product = el.dataset.product || null
    state.analyzing = product || '*'
    render()
    try {
      const r = await post('/v1/portfolio/analyze', product ? { product } : {})
      state.advice = r.report || null
      // 새 제안은 보고함에서 보인다
      await loadDesk().catch(() => {})
      if (state.advice?.source === 'rule' && state.advice?.errors?.length) toast(`AI 분석 실패 — 규칙 신호로 대신합니다: ${state.advice.errors[0]}`, 'error')
      else toast('분석을 마쳤습니다', 'ok')
    } finally {
      state.analyzing = null
      render()
    }
  },
  // ---- 보고함 카드 동작 (deskPage 주석 참고) ----
  async 'desk-ask'(el) {
    const c = deskCardOf(el.dataset.id)
    // 이미 논의 세션이 있으면 바로 연다
    if (c?.session) { openDeskChat(c, c.session); return }
    /* 새 논의는 내 의견·지시를 먼저 적어 넘긴다 (변경, 2026-11-27) — 클릭 즉시 정해진 분석이 자동 입력되던 것을,
     * 소유자가 "확인만 해줘 / 이미 처리됐으니 정리해줘"처럼 뜻을 정해 보내게 한다. 비우면 일반 분석으로 시작. */
    openModal(`<form data-act="desk-ask-go" data-id="${esc(el.dataset.id)}">
      <div class="card-head"><h3>제안 논의 — 내 의견 먼저</h3><button type="button" class="btn ghost sm" data-close>취소</button></div>
      <div class="small muted" style="margin-bottom:8px">${esc(c?.title || '')}</div>
      <textarea name="message" rows="3" placeholder="내 의견·지시 (예: 확인만 해줘 / 이미 처리됐으니 정리해줘) — 비우면 일반 분석으로 시작"></textarea>
      <div class="row" style="margin-top:8px"><span class="spacer"></span><button class="btn primary">대화 시작</button></div>
    </form>`)
  },
  async 'desk-chat'(el) {
    const c = deskCardOf(el.dataset.id)
    const sid = c?.report?.session || c?.session
    if (sid) openDeskChat(c, sid)
  },
  async 'desk-approve'(el) { await deskProcess(el.dataset.id, true) },
  async 'desk-process'(el) { await deskProcess(el.dataset.id) },
  async 'desk-approve-all'(el) { await deskApproveAll(el.dataset.product, el.dataset.mode) },
  // 처음 맡긴 범위 그대로 다시 한다 (승인한 것은 배포까지)
  async 'desk-reprocess'(el) { await deskProcess(el.dataset.id, !!deskCardOf(el.dataset.id)?.ship) },
  async 'desk-todo'(el) {
    const r = await deskAct(el.dataset.id, 'todo')
    if (r) toastTodo(r.card || deskCardOf(el.dataset.id), r.change)
  },
  async 'desk-later'(el) {
    const id = el.dataset.id
    showMenu(el, [
      { hint: '다시 결정할 것으로 올릴 날' },
      ...[['day', '내일'], ['week', '1주 뒤'], ['month', '1달 뒤']].map(([k, l]) => ({ label: `${l} (${laterDay(k)})`, run: () => deskAct(id, 'later', { until: laterDay(k) }) })),
    ])
  },
  async 'desk-delete'(el) {
    state.deskPanel = el.dataset.id
    state.deskDraft = null
    paintDesk()
    document.querySelector(`form.desk-del[data-id="${CSS.escape(el.dataset.id)}"] input[name="reason"]`)?.focus()
  },
  async 'desk-delete-cancel'() {
    state.deskPanel = null
    state.deskDraft = null
    paintDesk()
  },
  // 채팅 위 막대의 삭제: 이유를 메뉴로 바로 고른다 (메모는 보고함 패널에서)
  async 'desk-delete-menu'(el) {
    const id = el.dataset.id
    showMenu(el, [
      { hint: '왜 지우나요? 다음 제안에 반영됩니다' },
      ...Object.entries(DESK_REASON).map(([k, l]) => ({ label: l, cls: 'danger', run: () => deskAct(id, 'delete', { reason: k }) })),
    ])
  },
  async 'desk-cancel'(el) {
    if (!confirm('이 제안 처리를 멈출까요? 처리 중이면 지금까지 한 데서 멈추고 보고로 남습니다.')) return
    await deskAct(el.dataset.id, 'cancel')
  },
  async 'desk-done'(el) { await deskAct(el.dataset.id, 'done') },
  async 'desk-reopen'(el) { await deskAct(el.dataset.id, 'reopen') },
  async 'desk-change'(el) {
    const id = el.dataset.id
    if (!item('changes', id) && !item('workbench', id)) await loadWorkspace().catch(() => {})
    if (item('changes', id)) await openTaskDetail(id)
    else if (item('workbench', id)) await openMemo(id)
    else location.hash = el.dataset.product ? `#/tasks/${enc(el.dataset.product)}` : '#/inbox'
  },
  async 'desk-ack-all'() {
    if (!confirm('답할 보고를 모두 닫을까요? 보고는 지난 것에 남습니다.')) return
    await deskAck({ all: true }, '*')
  },
  async 'desk-undo'(el) {
    if (!confirm('이 자동 정리를 되돌릴까요?')) return
    const k = `k:${el.dataset.key}`
    state.deskBusy.add(k)
    state.deskErr.delete(k)
    paintDesk()
    try {
      await post('/v1/portfolio/autopilot/undo', { op_id: el.dataset.op })
      await Promise.all([loadDesk(), loadWorkspace(), loadAutopilot()].map((p) => p.catch(() => {})))
      toast('되돌렸습니다', 'ok')
    } catch (e) {
      state.deskErr.set(k, e.message || String(e))
    } finally {
      state.deskBusy.delete(k)
      paintDesk()
    }
  },
  async task(el) {
    await openTaskDetail(el.dataset.id)
  },
  async 'task-move'(el) { await openTaskMenu(el, el.dataset.id) },
  async 'task-approve'(el) { const c = item('changes', el.dataset.id); if (c) { closeModal(); await approve(c) } },
  async 'task-delete'(el) { const c = item('changes', el.dataset.id); if (c) { closeModal(); await deleteChange(c) } },
  async 'task-run'(el) { closeModal(); await startRunDialog(el.dataset.id) },
  async 'new-product'() { openNewProduct() },
  async 'product-archive'(el) {
    const p = item('products', el.dataset.id)
    if (!p) return
    const on = el.dataset.on === '1'
    await applyOp('product', p.id, 'update_field', { archived: on ? 'true' : 'false' }, p.revision)
    toast(on ? '보관했습니다 — 사이드바 맨 아래 보관됨에 있습니다' : '보관을 풀었습니다', 'ok')
    await reloadAndRender(true)
  },
  async 'product-delete'(el) { openDeleteProduct(el.dataset.id) },
  async 'product-delete-go'(el) { await deleteProduct(el.dataset.id, el.dataset.mode === 'all') },
  async 'release-add-change'(el) { await releaseAddChange(el) },
  async 'readiness-make'(el) {
    await post(`/v1/ws/ship-template/${enc(el.dataset.product)}`, { product_type: el.dataset.type })
    toast('출시 체크 목록을 만들었습니다', 'ok')
    await reloadAndRender()
  },
  async 'readiness-cycle'(el) {
    const next = { PENDING: ['IN_PROGRESS', 50], IN_PROGRESS: ['DONE', 100], DONE: ['PENDING', 0], BLOCKED: ['IN_PROGRESS', 50] }[el.dataset.status] || ['IN_PROGRESS', 50]
    await post(`/v1/ws/readiness/${enc(el.dataset.product)}`, { kind: el.dataset.kind, item: el.dataset.item, status: next[0], progress: next[1] })
    state.docs.clear()
    await reloadAndRender()
  },
  async 'milestone-status'(el) {
    const m = item('milestones', el.dataset.id)
    if (!m) return
    const next = { planned: 'active', active: 'done', done: 'planned' }[String(m.status || 'planned').toLowerCase()] || 'active'
    await applyOp('milestone', m.id, 'update_field', { status: next }, m.revision)
    await reloadAndRender()
  },
  async 'decision-supersede'(el) {
    const old = item('decisions', el.dataset.id)
    if (!old) return
    const others = byType('decisions').filter((d) => d.product === old.product && d.id !== old.id && d.status !== 'SUPERSEDED')
    showMenu(el, others.length ? [{ hint: '이 결정을 대신하는 새 결정' }, { sep: true }, ...others.map((d) => ({
      label: d.name,
      run: async () => {
        await applyOp('decision', old.id, 'update_field', { status: 'SUPERSEDED', superseded_by: d.id }, old.revision)
        await loadWorkspace()
        const n = item('decisions', d.id)
        if (n) await applyOp('decision', d.id, 'update_field', { supersedes: old.id }, n.revision)
        toast('대체됨으로 표시했습니다', 'ok')
        await reloadAndRender()
      },
    }))] : [{ hint: '대신할 다른 결정을 먼저 기록하세요' }])
  },
  async 'memo-edit'(el) { await openMemo(el.dataset.id) },
  async 'memo-delete'(el) {
    const w = item('workbench', el.dataset.id)
    if (w) await deleteMemo(w)
  },
  async 'idea-plan'(el) {
    const w = item('workbench', el.dataset.id)
    if (!w) return
    state.docs.delete(`workbench/${w.id}`)
    const d = await docFields('workbench', w.id)
    toast('기획 위저드를 엽니다 — AI 가 첫 질문을 준비합니다…', 'ok')
    const r = await post('/v1/plans', { idea: `${w.name}\n\n${d.body || ''}`.trim() })
    await applyOp('workbench', w.id, 'update_field', { status: 'promoted', plan: r.plan.id }, w.revision).catch(() => {})
    location.hash = `#/plan/${enc(r.plan.id)}`
  },
  async 'autopilot-run'(el) {
    el.disabled = true
    state.autopilot = await post('/v1/portfolio/autopilot')
    toast('자동 정리를 뒤에서 돌립니다 — 경쟁 앱 조사·코드 리뷰가 있으면 몇 분 걸립니다', 'ok')
    render()
    pollAutopilot()
  },
  // 할 일 자동정리 — 묻지 않고 바로 빈 본문으로 시작한다 (마친 일은 규칙으로 닫힌다, 2026-12-09)
  async 'tidy'(el) {
    el.disabled = true
    state.autopilot = await api('POST', '/v1/portfolio/tidy')
    toast('할 일 정리를 뒤에서 돌립니다 — 마친 일은 바로 닫히고, 옮긴 기록은 보고함 \'지난 것\'에서 되돌릴 수 있습니다', 'ok')
    render()
    pollAutopilot()
  },
  async 'copy-remote'(el) {
    const url = `${el.dataset.url}#token=${encodeURIComponent(token)}`
    if (await copyText(url)) toast('토큰이 붙은 주소를 복사했습니다 — 내 기기에서만 여세요', 'ok'); else prompt('주소를 복사하세요', url)
  },
  async issues(el) {
    await showIssues(el.dataset.service, el.dataset.product)
  },
  async 'gh-status'(el) {
    await showGithubStatus(el.dataset.product)
  },
  async 'issue-import'(el) {
    el.disabled = true
    try { await importIssue(Number(el.dataset.n), el) } finally { if (el.isConnected) el.disabled = false }
  },
  async 'issue-start'(el) {
    el.disabled = true
    try {
      const id = await startIssue(Number(el.dataset.n))
      if (id) await startRunDialog(id)
    } catch (e) {
      toast(e.message, 'error')
    } finally { if (el.isConnected) el.disabled = false }
  },
  async 'int-del'(el) {
    if (!confirm(`${el.dataset.label} 연결을 끊을까요? 저장한 토큰을 지웁니다.`)) return
    const r = await del(`/v1/integrations/${enc(el.dataset.service)}`)
    const still = { env: '환경변수', gh: 'GitHub CLI 로그인(gh auth logout 으로 끊기)' }[r.still]
    toast(still ? `저장한 토큰을 지웠지만 ${still}이 남아 있어 계속 연결됩니다` : '연결을 끊었습니다', still ? 'error' : 'ok')
    render()
  },
  async 'sales-cur'(el) {
    state.salesCur = el.dataset.cur
    render()
  },
  async 'sale-del'(el) {
    if (!confirm('이 판매 기록을 지울까요?')) return
    await del(`/v1/portfolio/sales/${enc(el.dataset.id)}`)
    toast('지웠습니다', 'ok')
    render()
  },
  async 'admob-auth'() {
    const r = await get('/v1/portfolio/admob/auth')
    if (r.url) window.open(r.url, '_blank', 'noopener')
    toast('브라우저에서 동의를 마친 뒤 이 화면을 새로 고치세요', 'ok')
  },
  async 'inbox-archive'(el) {
    const w = item('workbench', el.dataset.id)
    if (!w) return
    await applyOp('workbench', w.id, 'update_field', { status: 'archived' }, w.revision)
    toast('보관했습니다', 'ok')
    await reloadAndRender()
  },
  async 'inbox-promote'(el) {
    const w = item('workbench', el.dataset.id)
    if (!w) return
    const ps = (state.portfolio?.products || []).filter((p) => !p.archived)
    showMenu(el, [{ hint: '어느 제품의 아이디어로?' }, { sep: true }, ...ps.map((p) => ({
      label: p.name,
      run: async () => {
        await createChange(p.id, w.name)
        await loadWorkspace()
        const cur = item('workbench', w.id)
        if (cur) await applyOp('workbench', w.id, 'update_field', { status: 'promoted' }, cur.revision)
        toast(`${p.name} 아이디어로 옮겼습니다`, 'ok')
        await reloadAndRender()
      },
    }))])
  },
  async 'prov-default'(el) {
    const p = (state.providers?.providers || []).find((x) => x.id === el.dataset.id)
    if (!p) return
    if (!p.models?.length) throw new ApiError('모델 목록이 비어 있습니다 — 먼저 모델을 새로고침하세요')
    // 공용 선택기 (2026-12-24) — 이 provider 묶음 하나, 지금 기본 모델에 체크
    const d = state.providers?.default || {}
    showMenu(el, [{ hint: `${p.id} 의 기본 모델` }, { sep: true }, ...modelMenuEntries({
      groups: [{ id: '', models: p.models, missing: false }],
      value: d.provider === p.id ? d.model || '' : '',
      run: async (m) => {
        await put('/v1/providers/default', { provider: p.id, model: m })
        toast(`기본 모델: ${p.id} · ${m}`, 'ok')
        render()
      },
    })])
  },
  async 'fb-add'(el) {
    const chain = state.providers?.fallback?.chain || []
    // 공용 선택기 (2026-12-24) — 이미 순서에 든 모델은 빼고 provider 별로 보인다
    const groups = modelGroups(state.providers).map((g) => ({ ...g, models: g.models.filter((m) => !chain.includes(`${g.id}/${m}`)) }))
    const entries = modelMenuEntries({
      groups,
      run: (v) => saveFallback([...chain, v], `대체 순서에 ${v.slice(v.indexOf('/') + 1)} 를 더했습니다`),
      empty: '더할 모델이 없습니다 — 먼저 모델을 연결하세요',
    })
    showMenu(el, entries[0]?.hint && entries.length === 1 ? entries : [{ hint: '끝에 더할 모델' }, { sep: true }, ...entries])
  },
  async 'fb-move'(el) {
    const chain = [...(state.providers?.fallback?.chain || [])]
    const i = Number(el.dataset.i), j = i + Number(el.dataset.d)
    if (j < 0 || j >= chain.length) return
    ;[chain[i], chain[j]] = [chain[j], chain[i]]
    await saveFallback(chain, '순서를 바꿨습니다')
  },
  async 'fb-del'(el) {
    const chain = (state.providers?.fallback?.chain || []).filter((_, i) => i !== Number(el.dataset.i))
    await saveFallback(chain, '뺐습니다')
  },
  async 'fb-clear'() { await saveFallback([], '모델 대체를 껐습니다') },
  async 'fb-default'() { await saveFallback(null, '설정 파일(config.toml) 값으로 되돌렸습니다') },
  async 'run-open'(el) { await openRunTerminal(el.dataset.id, el.dataset.name || '작업 터미널') },
  async 'run-start'(el) { await startRunDialog(el.dataset.id) },
  async 'run-close'(el) {
    if (!confirm('작업을 멈추고 터미널을 닫을까요?')) return
    await post(`/v1/runs/${enc(el.dataset.id)}/close`)
    closeModal()
    await loadRuns()
    render()
  },
  async 'wt-merge'(el) {
    const { id, name, into } = el.dataset
    if (!confirm(`'${name}' 을 ${into} 에 합칠까요?\n커밋하지 않은 변경은 함께 커밋하고, 검증이 통과하면 올립니다.`)) return
    await post(`/v1/worktrees/${enc(id)}/merge`)
    toast('검증하고 합치는 중입니다 · 멈추면 이유가 여기에 남습니다', 'ok')
    await loadRuns()
    render()
  },
  async 'wt-discard'(el) {
    if (!confirm(`'${el.dataset.name}' 의 분리 폴더를 버릴까요?\n합치지 않은 변경과 커밋이 모두 사라집니다.`)) return
    await post(`/v1/worktrees/${enc(el.dataset.id)}/discard`)
    toast('버렸습니다', 'ok')
    await loadRuns()
    render()
  },
  async 'prov-models'(el) {
    const r = await post(`/v1/providers/${enc(el.dataset.id)}/models`)
    toast(`모델 ${r.models?.length ?? 0}개를 받았습니다`, 'ok')
    render()
  },
  async 'prov-del'(el) {
    if (!confirm(`'${el.dataset.id}' 연결을 지울까요? 저장된 키도 지워집니다.`)) return
    await del(`/v1/providers/${enc(el.dataset.id)}`)
    toast('지웠습니다', 'ok')
    render()
  },
  /* 할일 목록 에이전트 기록 보기 토글 (새, 2026-11-27) */
  async 'task-toggle-agent'() {
    state.taskShowAgent = !state.taskShowAgent
    render()
  },
  /* 메모함 에이전트 메모 보기 토글 (새, 2026-12-12) — 할 일과 같은 모양 */
  async 'memo-toggle-agent'() {
    state.memoShowAgent = !state.memoShowAgent
    render()
  },
}

const forms = {
  /* 물어보기 의견 작성 모달 제출 (새, 2026-11-27) — 내 의견·지시를 실어 논의를 시작하고 그 대화로 간다 */
  async 'desk-ask-go'(f) {
    const message = f.elements.message.value.trim()
    const id = f.dataset.id
    const r = await deskAct(id, 'discuss', { message: message || null })
    closeModal()
    if (r?.session) openDeskChat(r.card || deskCardOf(id), r.session)
  },
  // 보고함 삭제 패널: 이유(필수)·메모(선택)
  async 'desk-delete-go'(f) {
    const id = f.dataset.id
    const reason = f.querySelector('input[name="reason"]:checked')?.value || ''
    const note = f.elements.note?.value.trim() || ''
    state.deskDraft = { reason, note }
    if (!reason) {
      state.deskErr.set(id, '지우는 이유를 골라 주세요 — 다음 제안에 반영됩니다')
      paintDesk()
      return
    }
    const r = await deskAct(id, 'delete', note ? { reason, note } : { reason })
    if (r) {
      state.deskPanel = null
      state.deskDraft = null
      paintDesk()
    }
  },
  async 'task-save'(f) { await saveTaskDetail(f) },
  async 'product-create'(f) { await createProduct(f) },
  async 'milestone-add'(f) {
    const name = f.elements.name.value.trim()
    if (!name) return
    const product = f.dataset.product
    const fields = { product, name, status: 'planned' }
    if (f.elements.date.value) fields.target_date = f.elements.date.value
    await applyOp('milestone', `${product}-m-${slug(name) || uniq()}`, 'create', fields)
    toast('마일스톤을 만들었습니다', 'ok')
    await reloadAndRender()
  },
  async 'insight-add'(f) {
    const title = f.elements.title.value.trim()
    if (!title) return
    const product = f.dataset.product
    await applyOp('insight', `${product}-i-${slug(title) || uniq()}`, 'create', {
      product, name: title, kind: f.elements.kind.value, status: 'OPEN', source: 'web',
      '#body': `# ${title}\n\n${f.elements.content.value.trim()}\n`,
    })
    toast('기록했습니다', 'ok')
    await reloadAndRender()
  },
  async 'memo-save'(f) {
    const w = item('workbench', f.dataset.id)
    if (!w) return
    const name = f.elements.title.value.trim()
    if (name && name !== w.name) await applyOp('workbench', w.id, 'update_field', { name }, w.revision)
    await put(`/v1/ws/doc/workbench/${enc(w.id)}/body`, { body: f.elements.body.value })
    state.docs.delete(`workbench/${w.id}`)
    closeModal()
    toast('저장했습니다', 'ok')
    await reloadAndRender()
  },
  async 'agent-settings'(f) {
    const cur = (await get('/v1/ws/settings').catch(() => ({ settings: {} }))).settings || {}
    await put('/v1/ws/settings', { ...cur, agentCmd: f.elements.agentCmd.value.trim(), defaultDest: f.elements.defaultDest.value.trim() || '~/Desktop' })
    toast('저장했습니다', 'ok')
  },
  async 'run-start-go'(f) {
    const [provider, ...rest] = (f.elements.model.value || '').split('/')
    const r = await post('/v1/runs', {
      change: f.dataset.id, product: f.dataset.product, cwd: f.dataset.cwd,
      provider: f.elements.model.value ? provider : '', model: f.elements.model.value ? rest.join('/') : '', effort: f.elements.effort.value,
      instruction: f.elements.instruction.value.trim(),
    })
    closeModal()
    toast(r.existing ? '이미 돌고 있는 작업 터미널을 엽니다' : r.run.split ? '다른 작업이 폴더를 쓰고 있어 분리 폴더에서 시작했습니다' : '작업을 시작했습니다', 'ok')
    await loadRuns()
    render()
    await openRunTerminal(r.run.id, item('changes', f.dataset.id)?.name || '작업 터미널')
  },
  async 'deploy-start'(f) { await startDeploy(f.dataset.product, { ...deployOpts(f), dry_run: false }) },
  'search-go'(f) {
    const q = f.elements.q.value.trim()
    location.hash = q ? `#/search/${enc(q)}` : '#/search'
  },
  async 'adids-save'(f) {
    const body = {}
    for (const k of ['app_id', 'banner', 'interstitial', 'rewarded']) {
      const el = f.elements[k]
      if (el.value.trim() !== el.defaultValue) body[k] = el.value.trim()
    }
    if (!Object.keys(body).length) return toast('바뀐 값이 없습니다', 'ok')
    const r = await put(`/v1/portfolio/adids/${enc(f.dataset.product)}`, body)
    toast(r.changed?.length ? `저장했습니다 · ${r.changed.join(', ')} (커밋 전)` : '바뀐 값이 없습니다', 'ok')
    await render()
  },
  async 'listing-save'(f) {
    await put(`/v1/store-listing/${enc(f.dataset.product)}`, { listing: listingFromForm(f) })
    toast('문구를 저장했습니다. 스토어에는 아직 올라가지 않았습니다', 'ok')
    await render()
  },
  async 'mk-generate'(f) {
    const channels = [...f.querySelectorAll('input[name="channels"]:checked')].map((x) => x.value)
    if (!channels.length) {
      f.querySelector('button:not([type="button"])').disabled = false
      return toast('채널을 하나 이상 고르세요', 'error')
    }
    const pick = { model: f.elements.model?.value || '', effort: f.elements.effort?.value || '' }
    await post(`/v1/marketing/${enc(f.dataset.product)}/generate`, { channels, count: Number(f.elements.count.value) || 1, note: f.elements.note.value.trim(), ...pick })
    try { localStorage.setItem(mkPickKey, JSON.stringify(pick)) } catch {}
    toast('만들기 시작했습니다. 끝나면 아래에 쌓입니다', 'ok')
    await render()
  },
  async 'mk-brief'(f) {
    const body = f.elements.body.value.trim()
    if (!body) return toast('브리프가 비었습니다', 'error')
    await put(`/v1/marketing/${enc(f.dataset.product)}/brief`, { body })
    toast('브리프를 저장했습니다', 'ok')
    await render()
  },
  async 'mk-edit'(f) {
    await put(`/v1/marketing/${enc(f.dataset.product)}/items/${enc(f.dataset.id)}`, { title: f.elements.title.value, body: f.elements.body.value })
    closeModal()
    toast('고쳤습니다', 'ok')
    await render()
  },
  async 'plan-new'(f) {
    const idea = f.elements.idea.value.trim()
    const sel = f.elements.model.value
    const slash = sel.indexOf('/')
    const provider = slash > 0 ? sel.slice(0, slash) : null
    const model = slash > 0 ? sel.slice(slash + 1) : null
    const effort = f.elements.effort.value || null
    // 가이드·에셋·작업 폴더 (2026-12-21) — 고른 것만, 작업 폴더는 비워 두면 없이
    const picked = (name) => [...f.querySelectorAll(`input[name="${name}"]:checked`)].map((i) => i.value)
    const workdir = f.elements.workdir.value.trim()
    // 처리 중 시작 버튼을 잠그고 '준비 중'을 보인다 (겹쳐 시작 방지, 기획 UI 개선 2026-11-27)
    const btn = f.querySelector('.btn.primary')
    const btnText = btn?.textContent
    const input = f.querySelector('[data-plan-input]')
    if (btn) { btn.disabled = true; btn.textContent = 'AI가 첫 질문을 준비 중…' }
    input?.setAttribute('disabled', '')
    try {
      const r = await post('/v1/plans', { idea: idea || null, attachments: planTakeAttachments(idea), provider, model, effort, guides: picked('guides'), assets: picked('assets'), workdir: workdir || null })
      location.hash = `#/plan/${enc(r.plan.id)}`
    } catch (e) {
      if (btn) { btn.disabled = false; btn.textContent = btnText }
      input?.removeAttribute('disabled')
      throw e
    }
  },
  async 'plan-turn'(f) {
    const message = f.elements.message.value.trim()
    const attachments = planTakeAttachments(message)
    if (!message && !attachments.length) return
    await planCall(f.dataset.id, 'turn', { message, attachments })
  },
  'guide-save': saveGuide,
  async 'quick-add'(f) {
    const title = f.elements.title.value.trim()
    if (title.length < 2) return
    await createChange(f.dataset.product, title, f.dataset.status)
    toast('추가했습니다', 'ok')
    await reloadAndRender()
    $(`form[data-act="quick-add"][data-status="${f.dataset.status}"] input`)?.focus()
  },
  async 'new-release'(f) {
    const name = f.elements.name.value.trim()
    if (!name) return
    const product = f.dataset.product
    await applyOp('release', `${product}-${slug(name) || uniq()}`, 'create', {
      product, name, version_label: name, status: 'PLANNED', notes: f.elements.notes.value.trim(),
    })
    toast('출시를 만들었습니다', 'ok')
    await reloadAndRender()
  },
  async 'new-decision'(f) {
    const title = f.elements.title.value.trim()
    if (!title) return
    const product = f.dataset.product
    await applyOp('decision', `${product}-d-${slug(title) || uniq()}`, 'create', {
      product, title, name: title, decision: f.elements.decision.value.trim(), reason: '', status: 'ACTIVE',
      decided_at: new Date().toISOString(),
    })
    toast('기록했습니다', 'ok')
    await reloadAndRender()
  },
  async 'save-info'(f) { await saveInfo(f) },
  async 'int-save'(f) {
    const token = f.elements.token.value.trim()
    if (!token) return
    const r = await put(`/v1/integrations/${enc(f.dataset.service)}`, { token })
    f.elements.token.value = ''
    toast(`연결했습니다 · ${r.account || ''}`, 'ok')
    render()
  },
  async 'sale-add'(f) {
    const e = f.elements
    await post('/v1/portfolio/sales', {
      date: e.date.value, product: e.product.value, amount: Number(e.amount.value),
      currency: e.currency.value.trim().toUpperCase(), source: e.source.value.trim(), note: e.note.value.trim(),
    })
    state.salesCur = e.currency.value.trim().toUpperCase()
    toast('판매를 적었습니다', 'ok')
    render()
  },
  async capture(f) {
    const title = f.elements.title.value.trim()
    if (!title) return
    const fields = { status: 'captured', name: title }
    const body = f.elements.body?.value.trim()
    if (body) fields['#body'] = body
    await applyOp('workbench', slug(title) || `memo-${uniq()}`, 'create', fields)
    f.reset()
    toast('메모함에 담았습니다', 'ok')
    await reloadAndRender()
  },
  async 'save-conn'(f) {
    const settings = {}
    for (const k of ['play_key', 'admob_client', 'admob_token', 'play_sales_bucket']) settings[k] = f.elements[k].value.trim()
    await put('/v1/portfolio/settings', { settings })
    toast('저장했습니다', 'ok')
    render()
  },
  async 'save-sections'(f) {
    for (const el of f.querySelectorAll('select[name^="sec:"]')) {
      if (el.value !== el.dataset.cur) await put('/v1/portfolio/models', { section: el.name.slice(4), value: el.value })
    }
    for (const el of f.querySelectorAll('select[name^="eff:"]')) {
      if (el.value !== el.dataset.cur) await put('/v1/portfolio/models', { section: el.name.slice(4), effort: el.value })
    }
    if (state.sectionModels?.aside?.installed) {
      let model = f.elements.aside_model?.value ?? ''
      if (model === '__custom__') {
        model = (f.elements.aside_model_custom?.value || '').trim()
        if (!model) throw new Error('Aside 모델을 적어 주세요 — 예: openai/gpt-5.6-sol')
      }
      await put('/v1/portfolio/models', { aside: { model, effort: f.elements.aside_effort?.value ?? '' } })
    }
    toast('섹션별 모델을 저장했습니다', 'ok')
    render()
  },
  /* 분석 모델 저장 (변경, 2026-12-24) — 공용 선택기 한 칸('provider/model', 빈 값 = 기본)을 저장 값 두 개로 나눠 보낸다 (전과 같은 값) */
  async 'save-advice'(f) {
    const v = f.elements.advice_model.value
    const i = v.indexOf('/')
    const [provider, model] = i > 0 ? [v.slice(0, i), v.slice(i + 1)] : ['', '']
    await put('/v1/portfolio/settings', { settings: { advice_provider: provider, advice_model: model } })
    toast('분석 모델을 저장했습니다', 'ok')
    render()
  },
  async 'prov-add'(f) {
    const pr = (state.providers?.presets || []).find((p) => p.id === f.elements.preset.value)
    const draft = {
      preset: f.elements.preset.value,
      id: f.elements.id.value.trim() || f.elements.preset.value,
      api: pr?.api || 'openai-chat',
      base_url: f.elements.base_url.value.trim(),
    }
    const key = f.elements.key.value.trim()
    if (key) draft.key = key
    await post('/v1/providers', draft)
    f.elements.key.value = ''
    toast(`${draft.id} 를 연결했습니다`, 'ok')
    render()
  },
}

document.addEventListener('click', (ev) => {
  // 메뉴를 연 단추를 다시 누르면 닫기만 한다
  if (menuAnchor?.isConnected && menuAnchor.contains(ev.target) && !ev.target.closest('#popmenu')) { closeMenu(); return }
  if (!ev.target.closest('#popmenu')) closeMenu()
  const go = ev.target.closest('[data-go]')
  if (go) { location.hash = go.dataset.go; return }
  const th = ev.target.closest('[data-theme-set]')
  if (th) { setTheme(th.dataset.themeSet); return }
  // 행 안의 링크는 행 동작 대신 그대로 이동한다
  const a = ev.target.closest('a[href]')
  if (a && a.closest('[data-act]') && !a.matches('[data-act]')) return
  const el = ev.target.closest('[data-act]')
  if (!el || el.tagName === 'FORM' || el.tagName === 'SELECT') return
  const fn = actions[el.dataset.act]
  if (fn) { ev.preventDefault(); ev.stopPropagation(); guard(() => fn(el)) }
})

/* 항목 우클릭 메뉴 (새, 2026-11-19)
 * 변경 전 정책: 웹에는 우클릭 메뉴가 없어 할 일·메모·문서를 지우려면 상세 화면이나 단추를 찾아야 했다(문서 삭제는 아예 없었다).
 * 변경 후 정책: 할 일 목록·작업보드 카드·메모함 행·문서 행·보고함 카드/기록을 우클릭하면 열기·삭제 메뉴가 뜬다.
 *   삭제는 확인을 받고 기존 delete op 로 보내며, 보고함 카드는 이유 필수 패널을 연다. 자동 정리 기록은 /v1/desk/record/delete 로 감시 로그에서 영구히 지운다.
 * 변경 이유: 작업보드·보고함·메모함·문서 우클릭 삭제 (사용자 처리메모 4, 2026-11-19). xita 데스크탑과 같은 동작.
 * 영향 범위: data-ctx 표식이 붙은 행만 기본 메뉴를 막는다. 그 밖의 우클릭은 브라우저 기본 메뉴 그대로. */
document.addEventListener('contextmenu', (ev) => {
  const row = ev.target.closest?.('[data-ctx]')
  if (!row) return
  const kind = row.dataset.ctx, id = row.dataset.id || ''
  const entries = []
  if (kind === 'change') {
    const c = item('changes', id)
    if (!c) return
    entries.push({ hint: c.name }, { label: '열기', run: () => openTaskDetail(id) }, { sep: true },
      { label: '삭제…', cls: 'danger', run: () => deleteChange(c) })
  } else if (kind === 'memo') {
    const w = item('workbench', id)
    if (!w) return
    entries.push({ hint: w.name }, { label: '열기', run: () => openMemo(id) }, { sep: true },
      { label: '삭제…', cls: 'danger', run: () => deleteMemo(w) })
  } else if (kind === 'doc') {
    entries.push({ label: '열기', run: () => { location.hash = `#/docs/${enc(id)}` } }, { sep: true },
      { label: '삭제…', cls: 'danger', run: () => deleteDoc(id) })
  } else if (kind === 'asset') {
    entries.push({ label: '삭제…', cls: 'danger', run: () => deleteAsset(id) })
  } else if (kind === 'desk') {
    const c = deskCardOf(id)
    if (!c) return
    if (c.session || c.report?.session) entries.push({ label: '대화 열기', run: () => openDeskChat(c, c.report?.session || c.session) })
    if (deskWhere(c) !== 'working') entries.push({ sep: true }, { label: '삭제…', cls: 'danger', run: () => actions['desk-delete']({ dataset: { id } }) })
    if (!entries.length) return
  } else if (kind === 'deskrec') {
    if (row.dataset.op) entries.push({ sep: true }, { label: '되돌리기…', cls: 'danger', run: () => actions['desk-undo']({ dataset: { key: id, op: row.dataset.op } }) })
    entries.push({ sep: true }, { label: '삭제…', cls: 'danger', run: () => deskDeleteRecord(id) })
  } else return
  ev.preventDefault()
  showMenu(row, entries)
})

document.addEventListener('submit', (ev) => {
  const f = ev.target.closest('form[data-act]')
  if (!f) return
  ev.preventDefault()
  const fn = forms[f.dataset.act]
  if (!fn) return
  const btn = f.querySelector('button:not([type="button"])')
  if (btn) btn.disabled = true
  guard(() => fn(f)).finally(() => { if (btn?.isConnected) btn.disabled = false })
})

document.addEventListener('paste', (ev) => {
  if (ev.target.matches?.('textarea[data-plan-input]')) planPaste(ev)
})

/* 기획 입력 여러 줄 + 전송 단축키 (새, 2026-11-27) — textarea 는 Return 이 줄바꿈(여러 줄 입력).
 * ⌘/Ctrl+Return 으로 보내기(앱 ⌘Return 과 같은 동작). 폼 제출은 보내기 버튼과 같다. */
document.addEventListener('keydown', (ev) => {
  if (ev.target.matches?.('textarea[data-plan-input]') && ev.key === 'Enter' && (ev.metaKey || ev.ctrlKey)) {
    ev.preventDefault()
    ev.target.closest('form')?.requestSubmit()
  }
  // 작업 폴더 칸에서 Enter 는 폼을 보내지(기획을 시작하지) 않는다 — 칸에서 나가면 저장된다 (2026-12-21)
  if (ev.target.matches?.('input[name="workdir"], .plan-workdir input') && ev.key === 'Enter') ev.preventDefault()
})

document.addEventListener('change', (ev) => {
  const el = ev.target
  // 앱 보고에서 이번에 할 항목 고르기
  if (el.matches('input[data-desk-pick]')) {
    if (el.checked) deskOff.delete(el.dataset.deskPick)
    else deskOff.add(el.dataset.deskPick)
    paintDesk()
    return
  }
  if (el.matches('input[data-plan-file]')) {
    const ta = el.closest('form')?.querySelector('textarea[data-plan-input]')
    if (ta) [...el.files].forEach((f) => guard(() => planAttachFile(f, ta)))
    el.value = ''
  }
  // 에셋 올리기 (2026-12-21) — 고른 파일을 차례로 올리고 화면을 다시 그린다
  if (el.matches('input[data-asset-file]')) {
    const files = [...el.files]
    el.value = ''
    guard(() => uploadAssets(files))
  }
  // 가이드 올리기 창에서 글 파일을 고르면 비어 있는 이름·본문 칸을 채운다
  if (el.matches('input[data-guide-file]')) {
    const file = el.files?.[0]
    el.value = ''
    if (!file) return
    guard(async () => {
      const content = await file.text()
      if (content.includes('\u0000')) throw new ApiError(`${file.name} 은 글 파일이 아닙니다`)
      const f = el.closest('form')
      if (!f.elements.name.value.trim()) f.elements.name.value = file.name.replace(/\.[^.]+$/, '')
      if (!f.elements.body.value.trim()) f.elements.body.value = content.replace(/\r\n/g, '\n')
    })
  }
  // 기획의 작업 폴더 (2026-12-21) — 칸에서 나가면 바로 저장한다(빈 값이면 없음). 틀린 경로는 알리고 전 값으로 되돌린다
  if (el.matches('.plan-workdir input')) {
    const box = el.closest('.plan-workdir')
    guard(async () => {
      try {
        await post(`/v1/plans/${enc(box.dataset.id)}/setup`, { workdir: el.value.trim() })
        box.dataset.saved = el.value.trim()
      } catch (e) {
        el.value = box.dataset.saved || ''
        throw e
      }
    })
  }
  // 기획 진행 모델·추론 피커 — 고르면 /model 로 보내 다음 답부터 적용 (2026-11-27)
  if (el.matches('.plan-model-picker select')) {
    const picker = el.closest('.plan-model-picker')
    const sel = picker.querySelector('[data-kind="model"]').value
    const slash = sel.indexOf('/')
    const provider = slash > 0 ? sel.slice(0, slash) : null
    const model = slash > 0 ? sel.slice(slash + 1) : null
    const effort = picker.querySelector('[data-kind="effort"]').value || null
    guard(() => planModelChange(picker.dataset.id, provider, model, effort))
  }
  if (el.matches('select[data-act="release-status"]')) guard(() => setReleaseStatus(el.dataset.id, el.value))
  if (el.matches('select[data-act="task-filter"]')) location.hash = el.value ? `#/tasks/${enc(el.value)}` : '#/tasks'
  if (el.matches('select[data-act="board-filter"]')) location.hash = el.value ? `#/board/${enc(el.value)}` : '#/board'
  if (el.matches('select[data-act="preset-pick"]')) syncPresetForm(el.form)
  if (el.matches('input[data-act="sec-on"]')) {
    guard(async () => {
      await put('/v1/portfolio/models', { section: el.dataset.id, enabled: el.checked })
      toast(el.checked ? '섹션을 켰습니다' : '섹션을 껐습니다', 'ok')
      render()
    })
  }
  // Aside 모델 '직접 입력…' 을 고르면 입력칸을 연다
  if (el.matches('select[name="aside_model"]')) {
    const row = el.form?.querySelector('.aside-custom')
    if (row) {
      row.hidden = el.value !== '__custom__'
      if (!row.hidden) row.querySelector('input')?.focus()
    }
  }
  if (el.matches('input[data-act="aside-on"]')) {
    guard(async () => {
      await put('/v1/portfolio/models', { aside: { enabled: el.checked } })
      toast(el.checked ? '웹 조사를 Aside 로 합니다' : '웹 조사에 Aside 를 쓰지 않습니다', 'ok')
      render()
    })
  }
  if (el.matches('input[data-act="auto-research"]')) {
    guard(async () => {
      await put('/v1/portfolio/models', { auto_research: el.checked })
      toast(el.checked ? '자동 조사를 켰습니다' : '자동 조사를 껐습니다 — 출시·버전 맞추기만 합니다', 'ok')
      render()
    })
  }
  if (el.matches('input[data-act="update-beta"]')) {
    guard(async () => {
      await put('/v1/update', { channel: el.checked ? 'beta' : 'stable' })
      toast(el.checked ? '베타 업데이트를 받습니다' : '정식판만 받습니다', 'ok')
      render()
    })
  }
  if (el.matches('select[data-act="activity-product"]')) {
    location.hash = `#/activity/${el.dataset.tab}${el.value ? `/${enc(el.value)}` : ''}`
  }
})

/* 바깥 눌러 닫기 (변경)
 * 변경 전 정책: 메뉴는 문서의 click 으로만 닫았고, 좁은 화면 사이드바는 메뉴 단추나 화면 이동으로만 닫혔다.
 *   터치 기기는 빈 곳을 눌러도 click 이 문서까지 오지 않아 메뉴가 안 닫혔고, 열린 사이드바가 메뉴 단추를 덮어 닫을 길이 없었다.
 * 변경 후 정책: pointerdown 으로 바깥(메뉴·연 단추가 아닌 곳)을 누르면 메뉴를 닫는다. 사이드바는 바깥(어둡게 덮은 막)을 누르거나 Esc 면 닫힌다.
 * 변경 이유: "메뉴 한번 열리면 닫기 버튼도 없고 바깥쪽 눌러도 안 닫힌다" (소유자 2026-11-04).
 * 영향 범위: xita 웹의 팝 메뉴·상자와 좁은 화면(860px 이하) 사이드바. 연 단추를 다시 누르는 토글은 그대로. */
document.addEventListener('pointerdown', (ev) => {
  const t = ev.target
  const m = document.getElementById('popmenu')
  if (m && !m.contains(t)) {
    const b = t.closest?.('[data-ws]')
    const own = (menuAnchor?.isConnected && menuAnchor.contains(t)) || (b && menuOpenFor(b))
    if (!own) closeMenu()
  }
  if (document.body.classList.contains('nav-open') && !t.closest?.('#sidebar') && !t.closest?.('#menu-btn')) {
    document.body.classList.remove('nav-open')
    ev.preventDefault()
  }
})
document.addEventListener('keydown', (ev) => { if (ev.key === 'Escape') { closeMenu(); closeModal(); document.body.classList.remove('nav-open') } })
$('#menu-btn').innerHTML = icon('menu', '')
$('#menu-btn').addEventListener('click', () => document.body.classList.toggle('nav-open'))

// ---- 테마 -------------------------------------------------------------------

const THEME_KEY = 'xita.theme'
function currentTheme() { try { return localStorage.getItem(THEME_KEY) || 'system' } catch { return 'system' } }
/** 실제 적용 색 — 에디터 iframe 등 system 을 모르는 자식에게 넘긴다 (2026-11-17) */
function resolvedTheme() {
  const t = currentTheme()
  if (t !== 'system') return t
  return matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'
}
function setTheme(t) {
  try { localStorage.setItem(THEME_KEY, t) } catch {}
  applyTheme()
}
function applyTheme() {
  const t = currentTheme()
  if (t === 'system') document.documentElement.removeAttribute('data-theme')
  else document.documentElement.setAttribute('data-theme', t)
  document.querySelectorAll('[data-theme-set]').forEach((b) => b.classList.toggle('on', b.dataset.themeSet === t))
  // 떠 있는 탐색기 에디터에도 같은 색을 알린다
  document.querySelectorAll('.ws-editor').forEach((f) => f.contentWindow?.postMessage({ type: 'theme', theme: resolvedTheme() }, location.origin))
}
const themeSwitchHtml = () => `<div class="segmented">${[['system', '시스템'], ['light', '라이트'], ['dark', '다크']].map(([k, l]) => `<button class="${currentTheme() === k ? 'on' : ''}" data-theme-set="${k}">${l}</button>`).join('')}</div>`

// ---- AI 사용량 ----------------------------------------------------------------
/* AI 사용량 (새, 2026-11-26)
 * 변경 전 정책: 연결된 provider 의 5시간·주간 사용량을 볼 화면이 없었다.
 * 변경 후 정책: 사이드바 'AI 사용량'(#/usage) — 연결된 provider 카드마다 5시간·주간·월간 창의 사용률·초기화까지 남은 시간·
 *   예상 소진을 보인다. 열려 있는 동안 60초마다 다시 읽고(데몬이 5분 들고 있다), '새로 고침'은 캐시를 건너뛰게 한다.
 *   가져오지 못한 provider 는 상태별 우리말로만 안내한다(서버의 오류 문구를 그대로 내보내지 않는다).
 * 변경 이유: 각 provider 의 사용량과 소진 예상 시간을 xita 웹에서도 보게 (소유자 2026-11-26).
 * 영향 범위: 새 화면 하나와 `GET /v1/usage` (같은 컴퓨터에서 열린 화면만). 다른 화면은 그대로. */
// headers: 조회 API 없이 모델 응답에 실려 오는 한도(EXAONE 등)를 마지막으로 받은 값으로 보인다 (2026-12-11, 데스크탑 UsageLogic.kinds 와 같은 문구)
const USAGE_KIND = { zai: 'Z.AI Coding Plan', alibaba: 'Alibaba Token Plan', claude: 'Claude 구독', gemini: 'Gemini 구독', headers: '마지막 응답 기준', unsupported: '기타' }
const USAGE_STATE = { ok: ['ACTIVE', '정상'], error: ['FAILED', '조회 실패'], unsupported: ['', '조회 불가'], login_required: ['PENDING', '로그인 필요'] }

/** 남은 초 → "40분" · "2시간 13분" · "1일 3시간" */
function durText(secs) {
  const m = Math.max(0, Math.round(secs / 60))
  if (m < 60) return `${m}분`
  const h = Math.floor(m / 60)
  if (h < 24) return `${h}시간${m % 60 ? ` ${m % 60}분` : ''}`
  return `${Math.floor(h / 24)}일${h % 24 ? ` ${h % 24}시간` : ''}`
}

function usageAgo(updated, now) {
  if (updated == null) return ''
  const s = Math.max(0, now - updated)
  if (s < 60) return '방금'
  if (s < 3600) return `${Math.floor(s / 60)}분 전`
  if (s < 86400) return `${Math.floor(s / 3600)}시간 전`
  return `${Math.floor(s / 86400)}일 전`
}

/** 창 한 줄: 라벨·퍼센트·진행 막대·초기화까지·예상 소진 */
/** 창별 24시간 추이 (샘플은 데몬이 5분 간격으로 쌓는다) — 점이 2개 미만이면 빈칸 */
function usageSpark(points) {
  if (!points || points.length < 2) return ''
  const w = 200, h = 26, pad = 2
  const t0 = points[0][0], t1 = Math.max(points.at(-1)[0], t0 + 60)
  const x = (t) => pad + ((t - t0) / (t1 - t0)) * (w - pad * 2)
  const y = (p) => h - pad - (Math.max(0, Math.min(100, p)) / 100) * (h - pad * 2)
  const line = points.map(([t, p], i) => `${i ? 'L' : 'M'}${x(t).toFixed(1)},${y(p).toFixed(1)}`).join('')
  return `<svg class="usage-spark" viewBox="0 0 ${w} ${h}" preserveAspectRatio="none" title="최근 24시간 추이"><path d="${line}L${x(t1).toFixed(1)},${h - pad}L${x(t0).toFixed(1)},${h - pad}Z" fill="var(--accent)" opacity=".12"/><path d="${line}" fill="none" stroke="var(--accent)" stroke-width="1.5"/></svg>`
}

function usageWindow(w, now, points) {
  const pct = w.used_percent
  const shown = pct == null ? '—' : `${pct < 10 ? String(Number(pct.toFixed(1))) : Math.round(pct)}%`
  const color = pct >= 90 ? 'var(--red)' : pct >= 70 ? 'var(--orange)' : 'var(--accent)'
  const reset = w.resets_at == null ? '' : `${durText(w.resets_at - now)} 뒤 초기화`
  let pace = ''
  if (w.pace && pct != null) {
    pace = w.pace.lasts_to_reset || w.pace.eta_at == null
      ? '지금 페이스면 초기화까지 충분합니다'
      : w.pace.eta_at - now < 60 ? '지금 페이스면 곧 소진 예상' : `지금 페이스면 약 ${durText(w.pace.eta_at - now)} 뒤 소진 예상`
  }
  return `
  <div class="usage-win" data-usage-window="${esc(w.label)}">
    <div class="usage-win-head"><span class="title">${esc(w.label)}</span></div>
    <div class="usage-bar-row"><div class="bar usage-bar"><i style="width:${pct == null ? 0 : Math.max(0, Math.min(100, pct))}%;${pct == null ? '' : `background:${color}`}"></i></div><span class="usage-pct">${shown}</span></div>
    <div class="row small muted"><span>${esc(reset)}</span><span>${esc(pace)}</span></div>
    ${usageSpark(points)}
  </div>`
}

/** 가져오지 못했거나 보일 창이 없을 때의 안내 (상태별 우리말). 제공자마다 사정이 다른 로그인·도구는 종류로 가른다 */
function usageNote(p) {
  if (p.state === 'unsupported') {
    if (p.kind === 'alibaba') return '이 모델 연결의 사용량은 조회할 수 없습니다 — 토큰 플랜은 bl CLI 가, 코딩 플랜은 코딩 플랜 키가 필요합니다'
    if (p.kind === 'gemini') return '이 기기에서 agy CLI 를 찾을 수 없어 조회할 수 없습니다 — agy 를 설치하고 Google 계정으로 로그인해 주세요'
    return '이 모델 연결은 사용량 조회를 지원하지 않습니다'
  }
  if (p.state === 'login_required') return p.kind === 'alibaba' ? 'bl CLI 로그인이 필요합니다 (bl auth login --console)' : 'Claude Code 로그인이 필요합니다'
  if (p.state === 'error') return (p.windows || []).length ? '지금은 가져오지 못해 마지막에 받은 값을 보여 줍니다' : '사용량을 가져오지 못했습니다. 잠시 뒤 새로 고침해 주세요.'
  return (p.windows || []).length ? '' : '사용량 창 정보가 없습니다'
}

function usageCard(p, now) {
  const [st, label] = USAGE_STATE[p.state] || ['', '알 수 없음']
  const windows = p.windows || []
  const note = usageNote(p)
  const trend = (state.usageTrend?.providers || []).find((t) => t.id === p.id)?.windows || []
  const trendFor = (w) => trend.find((x) => x.label === w.label)?.points || []
  return `
  <div class="card usage-card" data-usage="${esc(p.id)}">
    <div class="card-head"><h3 class="ellipsis">${esc(p.name)}</h3>${chip(st, label)}</div>
    <div class="row small muted" style="margin:-6px 0 8px"><span>${esc(USAGE_KIND[p.kind] || p.kind)}</span>${p.name !== p.id ? `<span class="ellipsis">· ${esc(p.id)}</span>` : ''}</div>
    ${windows.map((w) => usageWindow(w, now, trendFor(w))).join('')}
    ${note ? `<div class="empty">${esc(note)}</div>` : ''}
    ${p.updated_at == null ? '' : `<div class="small muted" style="margin-top:10px">업데이트 ${esc(usageAgo(p.updated_at, now))}</div>`}
  </div>`
}

function usagePage() {
  const u = state.usage
  const now = u?.fetched_at ?? Date.now() / 1000
  const head = `
  <div class="page-head">
    <div class="titles"><h1>AI 사용량</h1><div class="subtitle">연결된 모델의 사용량과 소진 예상 · 제공자마다 알려 주는 창이 다릅니다(5시간·주간·월간 등) · 5분마다 새로 받습니다</div></div>
    <button class="btn" data-act="usage-refresh" ${state.usageBusy ? 'disabled' : ''}>${state.usageBusy ? '<span class="spin"></span>' : ''}새로 고침</button>
  </div>`
  if (!u) {
    return head + (state.usageError
      ? '<div class="card empty">사용량을 불러오지 못했습니다. 다른 기기에서 열었다면 이 컴퓨터의 브라우저에서 확인해 주세요.</div>'
      : '<div class="loading">불러오는 중…</div>')
  }
  const ps = u.providers || []
  return head + (ps.length
    ? `<div class="usage-grid">${ps.map((p) => usageCard(p, now)).join('')}</div>`
    : '<div class="card empty">연결된 모델이 없습니다. 설정에서 provider 를 연결하세요.</div>')
}

const onUsagePage = () => route().startsWith('#/usage')

/** 데몬에서 읽는다. 실패하면 마지막 성공 값은 그대로 두고 까닭만 남긴다 */
async function loadUsage(refresh = false) {
  try {
    state.usage = await get(`/v1/usage${refresh ? '?refresh=1' : ''}`)
    // 추이는 없어도 사용량 화면은 산다 — 샘플이 아직 안 쌓였으면 빈칸
    try { state.usageTrend = await get('/v1/usage/trend?hours=24') } catch { state.usageTrend = null }
    state.usageError = null
    return true
  } catch (e) {
    state.usageError = e.message
    return false
  }
}

function paintUsage() {
  const main = $('#main')
  if (main && onUsagePage()) main.innerHTML = usagePage()
}

/** 이 화면이 열려 있는 동안 60초마다 다시 읽는다 (숨겨져 있거나 창·메뉴가 열려 있으면 다시 그리지 않는다) */
let usageTimer = null
function scheduleUsagePoll() {
  clearTimeout(usageTimer)
  usageTimer = setTimeout(async () => {
    if (!onUsagePage()) return
    if (!document.hidden && !document.getElementById('modal') && !document.getElementById('popmenu')) {
      await loadUsage()
      paintUsage()
    }
    scheduleUsagePoll()
  }, 60000)
}

// ---- 시작 -------------------------------------------------------------------

applyTheme()
if (!token) {
  $('#sidebar').style.display = 'none'
  $('#main').innerHTML = `<div class="gate"><h1>Xita</h1><p class="muted">이 맥의 Xita 데몬에 연결하려면 토큰이 필요합니다.</p>
    <p>xita 데스크탑 › 설정 › xita 웹 › ‘주소 복사’로 받은 주소를 그대로 열거나, 그 주소나 토큰을 아래에 붙여 넣으세요. 이 기기에 기억됩니다.</p>
    <form id="token-form" class="row" style="gap:8px;margin-top:12px"><input name="t" type="password" autocomplete="off" placeholder="토큰 또는 #token= 이 붙은 주소" style="flex:1"><button class="btn primary">연결</button></form>
    <p class="small faint" style="margin-top:12px">이 맥에서는 터미널의 <code>xita web</code> 이나 xita 데스크탑의 ‘웹에서 열기’로도 열립니다.</p></div>`
  $('#token-form').addEventListener('submit', (ev) => {
    ev.preventDefault()
    const raw = ev.target.elements.t.value.trim()
    const m = raw.match(/token=([^&\s]+)/)
    const t = m ? decodeURIComponent(m[1]) : raw
    if (!t) return
    saveToken(t)
    location.hash = '#/home'
    location.reload()
  })
} else {
  window.addEventListener('hashchange', () => { render(); applyTheme() })
  // 탭이 다시 보이거나 인터넷이 다시 붙으면 떠 있는 채팅을 뒤에서 다시 맞춘다 (Workspace.resync)
  const resync = () => { if (!document.hidden) [...workspaces.values(), deskChat, globalChat].forEach((w) => w && guard(() => w.resync())) }
  document.addEventListener('visibilitychange', resync)
  window.addEventListener('pageshow', (e) => { if (e.persisted) resync() })
  window.addEventListener('online', resync)
  bootLoad()
  // 사이드바 에이전트 섹션 — 지금 활동 중인 세션을 5초마다 따라간다 (데스크탑과 같다, 탭이 숨어 있으면 건너뜀)
  pollAgents()
  setInterval(() => { if (!document.hidden) pollAgents() }, 5000)
  // 데몬이 백그라운드로 모은 값을 따라간다 (메뉴가 열려 있거나 입력 중이면 건너뜀)
  setInterval(() => {
    if (document.hidden || document.getElementById('popmenu') || document.getElementById('modal')) return
    const a = document.activeElement
    if (a && ['INPUT', 'TEXTAREA', 'SELECT'].includes(a.tagName)) return
    if (state.refreshing || state.analyzing) return
    loadAll().then(render)
  }, 5 * 60 * 1000)
}
