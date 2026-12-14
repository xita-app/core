/* xita 탐색기 코드 에디터 (새, 2026-11-17)
 * 정책: CodeMirror 5 기반 간이 코드 에디터 — syntax 색상(모드 21종)·줄번호·표준 단축키(Home/End·⌘F 찾기·⌘/ 주석·⌘Z 되돌리기·들여쓰기)·
 *   괄호 짝 맞춤/자동 닫기·저장(⌘S·단추). 웹 탐색기는 iframe, 앱 탐색기는 WKWebView 로 같은 페이지를 쓴다.
 * 받는 값: 주소 프래그먼트 #token=…&path=…&theme=light|dark&line=N, postMessage {type:'open'|'reload'|'theme', …}.
 * 내보내는 값: 부모 창에 {type:'xita-editor', event:'loaded'|'dirty'|'saved', path, dirty} (같은 출처만).
 * 저장하지 않은 변경은 파일 전환 때 인라인 확인 바(저장/버리기/취소)로 지킨다 — 네이티브 대화상자는 쓰지 않는다(앱 WKWebView 호환). */
'use strict'

const params = new URLSearchParams(location.hash.slice(1))
const token = params.get('token') || ''
let path = params.get('path') || ''
let dirty = false
let pending = null
let noteMode = false

const $ = (s) => document.querySelector(s)
const nameEl = $('.ed-name')
const statusEl = $('.ed-status')
const saveBtn = $('#ed-save')
const guard = $('#ed-guard')
const note = $('#ed-note')

document.documentElement.dataset.theme = params.get('theme') === 'dark' ? 'dark' : 'light'

async function api(method, p, body) {
  const init = { method, headers: { Authorization: `Bearer ${token}` } }
  if (body !== undefined) {
    init.headers['Content-Type'] = 'application/json'
    init.body = JSON.stringify(body)
  }
  const r = await fetch(p, init)
  const j = await r.json().catch(() => ({}))
  if (!r.ok) throw new Error(j.error || `${r.status}`)
  return j
}

/* 확장자 → CodeMirror 모드 (벤더링한 21종 안에서 고른다) */
const MODE_BY_EXT = {
  js: 'javascript', mjs: 'javascript', cjs: 'javascript', ts: 'text/typescript', mts: 'text/typescript',
  json: 'application/json', jsonl: 'application/json', map: 'application/json',
  rs: 'rust', swift: 'swift', py: 'python', pyi: 'python', go: 'go',
  java: 'text/x-java', c: 'text/x-csrc', h: 'text/x-csrc', cpp: 'text/x-c++src', cc: 'text/x-c++src',
  cxx: 'text/x-c++src', hpp: 'text/x-c++src', cs: 'text/x-csharp', kt: 'text/x-kotlin', kts: 'text/x-kotlin',
  scala: 'text/x-scala', m: 'text/x-objectivec', mm: 'text/x-objectivec',
  rb: 'ruby', php: 'php', sh: 'shell', bash: 'shell', zsh: 'shell', sql: 'sql',
  yml: 'yaml', yaml: 'yaml', md: 'markdown', markdown: 'markdown', toml: 'toml',
  lua: 'lua', pl: 'perl', pm: 'perl', r: 'r', dart: 'dart', properties: 'properties',
  xml: 'xml', svg: 'xml', html: 'htmlmixed', htm: 'htmlmixed', vue: 'htmlmixed',
  css: 'css', scss: 'text/x-scss', less: 'text/x-less',
}
function modeFor(p) {
  const base = p.split('/').pop().toLowerCase()
  if (base === 'dockerfile') return 'dockerfile'
  if (base === 'makefile' || base === 'gnumakefile') return 'shell'
  if (base.startsWith('.env') || base === '.gitignore' || base === '.editorconfig') return 'properties'
  const ext = base.includes('.') ? base.split('.').pop() : ''
  return MODE_BY_EXT[ext] || 'text/plain'
}

const cm = CodeMirror($('#ed-host'), {
  value: '',
  mode: 'text/plain',
  lineNumbers: true,
  lineWrapping: false,
  indentUnit: 2,
  tabSize: 2,
  indentWithTabs: false,
  smartIndent: true,
  matchBrackets: true,
  autoCloseBrackets: true,
  styleActiveLine: true,
  viewportMargin: 30,
  inputStyle: 'textarea',
  // 표준 단축키 — Home/End·⌘A·⌘Z·화살표는 CodeMirror 기본 키맵이 그대로 처리한다
  extraKeys: {
    'Cmd-S': () => save(), 'Ctrl-S': () => save(),
    'Cmd-F': 'findPersistent', 'Ctrl-F': 'findPersistent',
    'Cmd-/': 'toggleComment', 'Ctrl-/': 'toggleComment',
  },
})

function emit(event) {
  try { window.parent.postMessage({ type: 'xita-editor', event, path, dirty }, location.origin) } catch {}
}

function setStatus(text, kind) {
  statusEl.textContent = text
  statusEl.className = `ed-status${kind ? ` ${kind}` : ''}`
}

function setDirty(v) {
  dirty = v
  saveBtn.disabled = !v || noteMode
  nameEl.textContent = (path.split('/').pop() || '파일') + (v ? ' ●' : '')
  emit(v ? 'dirty' : 'loaded')
}

function showNote(text) {
  noteMode = true
  note.textContent = text
  note.hidden = false
  $('#ed-host').style.display = 'none'
  saveBtn.disabled = true
  setStatus('')
}

function hideNote() {
  noteMode = false
  note.hidden = true
  $('#ed-host').style.display = ''
}

function gotoLine(n) {
  if (!n || n < 1) return
  const line = Math.min(n - 1, cm.lineCount() - 1)
  cm.setCursor({ line, ch: 0 })
  cm.scrollIntoView({ line, ch: 0 }, 60)
  cm.addLineClass(line, 'background', 'ed-line-on')
  setTimeout(() => cm.removeLineClass(line, 'background', 'ed-line-on'), 2000)
}

async function openFile(p, line) {
  path = p
  nameEl.title = p
  nameEl.textContent = p.split('/').pop() || '파일'
  setStatus('읽는 중…')
  try {
    const r = await api('GET', `/v1/dev/file?path=${encodeURIComponent(p)}`)
    if (r.text == null) {
      showNote(r.note === 'too_large' ? `파일이 커서(${Math.round(r.size / 1024)}KB) 편집하지 않습니다. 열기를 누르세요.`
        : r.image ? '그림 파일은 탐색기 미리보기에서 봅니다.'
        : '글자 파일이 아니라 편집할 수 없습니다.')
      return
    }
    hideNote()
    cm.setOption('mode', modeFor(p))
    cm.setValue(r.text)
    cm.clearHistory()
    setDirty(false)
    setStatus(`${r.text.split('\n').length}줄`)
    gotoLine(Number(line) || 0)
    cm.focus()
  } catch (e) {
    showNote(`읽지 못했습니다 — ${e.message}`)
  }
}

async function save() {
  if (!dirty || noteMode || !path) return false
  setStatus('저장 중…')
  try {
    await api('POST', '/v1/dev/file/save', { path, text: cm.getValue() })
    setDirty(false)
    const t = new Date()
    setStatus(`저장됨 · ${String(t.getHours()).padStart(2, '0')}:${String(t.getMinutes()).padStart(2, '0')}`, 'ok')
    emit('saved')
    return true
  } catch (e) {
    setStatus(`저장 실패 — ${e.message}`, 'err')
    return false
  }
}

cm.on('change', (_c, change) => {
  if (change.origin !== 'setValue' && !dirty) setDirty(true)
})

saveBtn.addEventListener('click', () => save())
$('#ed-reload').addEventListener('click', () => requestOpen({ path, line: 0 }))

/* 파일 전환 요청 — 더러운 글이 있으면 확인 바를 띄운다 */
function requestOpen(req) {
  if (dirty && !noteMode) {
    pending = req
    guard.hidden = false
    return
  }
  openFile(req.path, req.line)
}
$('#guard-save').addEventListener('click', async () => {
  if (await save()) { guard.hidden = true; const p = pending; pending = null; if (p) openFile(p.path, p.line) }
})
$('#guard-drop').addEventListener('click', () => {
  guard.hidden = true
  const p = pending
  pending = null
  setDirty(false)
  if (p) openFile(p.path, p.line)
})
$('#guard-cancel').addEventListener('click', () => { guard.hidden = true; pending = null })

window.addEventListener('message', (e) => {
  if (e.origin !== location.origin || !e.data || e.data.type === 'xita-editor') return
  if (e.data.type === 'open' && e.data.path) requestOpen({ path: e.data.path, line: Number(e.data.line) || 0 })
  else if (e.data.type === 'reload') requestOpen({ path, line: 0 })
  else if (e.data.type === 'theme') document.documentElement.dataset.theme = e.data.theme === 'dark' ? 'dark' : 'light'
})

// 편집기 밖(도구 줄)에 포커스가 있어도 ⌘S/Ctrl+S 가 저장한다
document.addEventListener('keydown', (e) => {
  if ((e.metaKey || e.ctrlKey) && !e.altKey && e.key.toLowerCase() === 's') {
    e.preventDefault()
    save()
  }
})

if (path) openFile(path, Number(params.get('line')) || 0)
else showNote('탐색기에서 파일을 고르면 여기서 편집합니다.')