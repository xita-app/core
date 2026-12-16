//! 세션 하나의 도구 상태: 읽은 파일 기록(수정 안전장치), 파일 체크포인트(되돌리기), 백그라운드 셸, 할 일 목록.
//!
//! 모델·provider 를 바꿔 에이전트를 다시 만들어도 같은 세션이면 이 상태를 그대로 쓴다 ([`crate::Runner`] 가 들고 있다).
//! 체크포인트는 세션 폴더 `checkpoints/` 에 남아 세션을 이어 열어도 되돌릴 수 있다.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// 파일을 읽은 시점의 모양. 수정 시각과 크기가 다르면 그 사이에 바뀐 것이다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    pub fn of(path: &Path) -> Option<Self> {
        let m = std::fs::metadata(path).ok()?;
        Some(Self { modified: m.modified().ok(), len: m.len() })
    }
}

/* `created`(이 세션에서 에이전트가 만든 파일·폴더) 기록을 뺀다 (2026-11-25)
 * 변경 전 정책: write_file 이 새로 만든 파일·폴더를 세션 폴더 `created.json` 에 남겼고, auto 모드가 그것을 지울 때는 묻지 않았다.
 * 변경 후 정책: 기록하지 않는다 — auto 모드는 홈 전체가 아닌 폴더 삭제를 묻지 않아 쓸 곳이 없다 (`crate::danger`).
 * 변경 이유: 읽는 곳 없이 세션 폴더에 파일을 남기지 않게 (소유자 2026-11-25, 기록 xita-d-auto-full-access).
 * 영향 범위: 세션 폴더 `created.json` (있던 파일은 지우지 않고 무시한다).
 */
pub struct Workbench {
    /// 이 세션에서 read_file 로 읽었거나 직접 쓴 파일
    reads: Mutex<HashMap<PathBuf, Stamp>>,
    /// 이 세션에서 read_file 로 읽은 파일별 SHA-256 해시 이력 (로컬 프루닝 버전 비교용)
    read_hashes: Mutex<HashMap<PathBuf, Vec<String>>>,
    pub checkpoints: Checkpoints,
    pub jobs: crate::jobs::Jobs,
    /// 백그라운드 서브에이전트 과제 (agent 도구 background 옵션)
    pub tasks: crate::subagent::Tasks,
    pub todos: Mutex<Vec<crate::todo::Todo>>,
    /// 다음 사용자 메시지 앞에 붙여 모델에게 알릴 일 (/rewind 등 대화 밖에서 바뀐 것). 바꿀 때는 [`Workbench::note`].
    pub notes: Mutex<Vec<String>>,
    notes_file: PathBuf,
    /// 사용자가 메시지에 적어 이 세션에서 연 경로 (파일 도구 허용, 세션 폴더 `granted.json` 에 남는다)
    pub granted: std::sync::Arc<std::sync::RwLock<Vec<PathBuf>>>,
    granted_file: PathBuf,
    /// 이번 턴에 사용자가 보낸 말 (배포 직접 지시 확인: `xita_deploy` 의 `owner_quote`)
    pub owner_said: std::sync::Arc<Mutex<String>>,
    /// 지문+영수증 기반 완료 게이트의 턴 단위 공유 상태 (`verify::VerificationHook`)
    pub verify_state: std::sync::Arc<Mutex<crate::verify::GateState>>,
}

impl Workbench {
    pub fn new(session_dir: &Path) -> Self {
        /* 백그라운드 과제 복구 (변경, 2026-11-19, C3)
         * 변경 전 정책: 과제는 메모리뿐이라(Tasks::default) 세션을 다시 열면 목록·보고가 사라졌다. 완료 노트는
         *   notes.json 에 남아 "task_check 로 읽으라" 는 안내만 남고 보고가 없는 깨진 상태가 됐다.
         * 변경 후 정책: 세션 폴더 tasks.json 을 읽어 연다. 돌던 과제는 끊긴 것으로 표시하고 그 사실을 노트로 남긴다.
         * 변경 이유: 데몬 재시작이 과제 보고를 조용히 삼켰다 (소유자 지시 2026-11-19).
         * 영향 범위: 같은 세션을 다시 열 때 노트가 늘 수 있다. 과제가 없던 세션은 지금과 같다. */
        let (tasks, interrupted) = crate::subagent::Tasks::open(session_dir);
        let bench = Self {
            reads: Mutex::new(HashMap::new()),
            read_hashes: Mutex::new(HashMap::new()),
            checkpoints: Checkpoints::new(session_dir.join("checkpoints")),
            jobs: crate::jobs::Jobs::open(session_dir),
            tasks,
            todos: Mutex::new(vec![]),
            notes: Mutex::new(
                std::fs::read_to_string(session_dir.join("notes.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default(),
            ),
            notes_file: session_dir.join("notes.json"),
            granted: std::sync::Arc::new(std::sync::RwLock::new(
                std::fs::read_to_string(session_dir.join("granted.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default(),
            )),
            granted_file: session_dir.join("granted.json"),
            owner_said: Default::default(),
            verify_state: Default::default(),
        };
        for note in interrupted {
            bench.note(note);
        }
        bench
    }

    /// 이 세션에서 `read_file` 로 읽은 파일의 SHA-256 해시를 순서대로 기록한다 (로컬 프루닝 버전 판정용)
    pub fn record_read_hash(&self, path: &Path, hash: String) {
        self.read_hashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(path.to_path_buf())
            .or_default()
            .push(hash);
    }

    pub fn read_hashes_snapshot(&self) -> HashMap<PathBuf, Vec<String>> {
        self.read_hashes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// 사용자가 적은 경로를 이 세션의 허용 경로에 더한다 (새로 더한 것만 돌려준다)
    pub fn grant(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut g = self.granted.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let added: Vec<PathBuf> = paths.into_iter().filter(|p| !g.iter().any(|x| p.starts_with(x))).collect();
        if !added.is_empty() {
            g.extend(added.iter().cloned());
            if let Ok(text) = serde_json::to_string(&*g) {
                let _ = std::fs::write(&self.granted_file, text);
            }
        }
        added
    }

    /* 허용 목록은 메모리에만 더한다 (추가, 2026-11-26)
     * 변경 전 정책: 더한 경로는 모두 `granted.json` 에 적었다.
     * 변경 후 정책: 이 함수로 더한 경로는 메모리 목록에만 남는다 — auto 모드가 허용 폴더 밖 쓰기를 통과시킬 때 쓴다.
     * 변경 이유: 그 경로는 사용자가 채팅에 적어 연 것이 아니라 에이전트가 쓴 대상이다. 파일에 적으면 쓴 파일마다 한 줄씩 쌓여
     *   사용자가 연 경로 목록과 섞였다.
     * 영향 범위: 이 프로세스가 돌아 있는 동안의 파일 도구 허용 목록. `granted.json` 은 그대로다. */
    pub fn grant_transient(&self, paths: Vec<PathBuf>) {
        let mut g = self.granted.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        for p in paths {
            if !g.iter().any(|x| p.starts_with(x)) {
                g.push(p);
            }
        }
    }

    /*
     * 변경 전 정책: 다음 사용자 메시지 앞에 붙일 알림(/rewind 등)은 메모리에만 있어, 보내기 전에 세션을 다시 열면
     *   (/reload·/resume·종료 후 -s) 사라졌다. 모델은 파일이 되돌려진 줄 모르고 옛 내용을 기준으로 고칠 수 있었다.
     * 변경 후 정책: 세션 폴더 `notes.json` 에도 적고, 세션을 열 때 읽어 온다. 꺼내 보내면 파일을 지운다.
     * 변경 이유: 이어 연 세션이 작업 당시 상황을 빠짐없이 이어가게 (사용자 요청).
     * 영향 범위: 보내지 않은 알림이 있을 때만 생기는 세션 폴더 파일 하나.
     */
    pub fn note(&self, text: String) {
        let mut notes = self.notes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        notes.push(text);
        let _ = std::fs::write(&self.notes_file, serde_json::to_vec(&*notes).unwrap_or_default());
    }

    /// 지금 모양을 읽은 것으로 기록한다 (read_file, 직접 쓴 뒤)
    /// 모아 둔 알림을 꺼낸다 (Runner 가 다음 사용자 메시지 앞에 붙인다)
    pub fn take_notes(&self) -> Vec<String> {
        let taken = std::mem::take(&mut *self.notes.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        if !taken.is_empty() {
            let _ = std::fs::remove_file(&self.notes_file);
        }
        taken
    }

    pub fn remember(&self, path: &Path) {
        if let Some(s) = Stamp::of(path) {
            self.reads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(path.to_path_buf(), s);
        }
    }

    /*
     * 변경 전 정책: edit_file·write_file 은 읽지 않은 파일도, 읽은 뒤 바뀐 파일도 그대로 고치거나 덮어썼다.
     * 변경 후 정책: 이미 있는 파일을 고치거나 덮어쓰려면 이 세션에서 read_file 로 읽었어야 하고, 읽은(또는 직접 쓴)
     *   뒤로 수정 시각·크기가 바뀌지 않았어야 한다. 아니면 실행하지 않고 다시 읽으라고 돌려준다. 새 파일은 그대로 만든다.
     * 변경 이유: 모델이 본 적 없는 내용을 덮어쓰거나, 셸·사람이 바꾼 뒤의 낡은 내용을 기준으로 고치는 사고를 막는다
     *   (읽기 후 수정 안전장치 — 사용자 요청).
     * 영향 범위: 이미 있는 파일에 대한 edit_file·write_file. 셸로 파일을 바꾼 뒤에는 다시 읽어야 고칠 수 있다.
     */
    pub fn check_fresh(&self, path: &Path) -> Result<(), String> {
        let Some(now) = Stamp::of(path) else { return Ok(()) };
        match self.reads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(path) {
            None => Err(format!(
                "{} already exists and you have not read it in this session; read it with read_file first",
                path.display()
            )),
            Some(seen) if *seen != now => Err(format!(
                "{} changed since you last read it (a command or someone else modified it); read it again before changing it",
                path.display()
            )),
            Some(_) => Ok(()),
        }
    }
}

/// 체크포인트 기록 한 줄 (`checkpoints/index.jsonl`)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum Row {
    /// `turn` 에 `path` 를 처음 바꾸기 전 모습. `backup` 이 없으면 그때 파일이 없었다.
    Saved { turn: u64, path: PathBuf, backup: Option<String> },
    /// 이 턴의 변경을 되돌렸다
    Rewound { rewound: u64 },
}

/// 턴 하나에서 바뀐 파일들
#[derive(Debug, Clone, PartialEq)]
pub struct TurnFiles {
    pub turn: u64,
    pub files: Vec<PathBuf>,
}

/*
 * 변경 전 정책: 모델이 고친 파일을 되돌릴 방법이 없었다 (`xita_undo` 는 작업 보드 기록만 되돌린다).
 * 변경 후 정책: edit_file·write_file 이 턴마다 파일을 처음 바꾸기 직전 모습을 세션 폴더 `checkpoints/` 에 남긴다.
 *   `/rewind` 는 아직 되돌리지 않은 가장 최근 턴의 파일을 그 턴 전으로 되돌린다 (새로 만든 파일은 지운다).
 *   `/rewind <턴>` 은 그 턴부터 최근까지 모두 되돌린다.
 * 변경 이유: checkpoint·rewind 로 잘못된 수정을 한 번에 되돌리게 (사용자 요청).
 * 영향 범위: edit_file·write_file 로 바꾼 파일만. 셸 명령(`rm`, `sed -i`, 빌드)이 바꾼 파일은 되돌리지 못한다.
 */
pub struct Checkpoints {
    dir: PathBuf,
    /// 지금 도는 턴 (Runner 가 턴마다 정한다)
    turn: AtomicU64,
    /// 이 턴에 이미 남긴 파일 (같은 턴에 두 번 바꾸면 처음 모습만 남긴다)
    saved: Mutex<BTreeMap<(u64, PathBuf), ()>>,
}

impl Checkpoints {
    fn new(dir: PathBuf) -> Self {
        Self { dir, turn: AtomicU64::new(0), saved: Mutex::new(BTreeMap::new()) }
    }

    pub fn set_turn(&self, turn: u64) {
        self.turn.store(turn, Ordering::SeqCst);
    }

    fn rows(&self) -> Vec<Row> {
        std::fs::read_to_string(self.dir.join("index.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    fn append(&self, row: &Row) -> std::io::Result<()> {
        use std::io::Write;
        std::fs::create_dir_all(&self.dir)?;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("index.jsonl"))?;
        writeln!(f, "{}", serde_json::to_string(row).expect("row json"))
    }

    /// 파일을 바꾸기 직전에 부른다. 이번 턴에 처음이면 지금 모습을 남긴다.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let turn = self.turn.load(Ordering::SeqCst);
        let key = (turn, path.to_path_buf());
        let mut saved = self.saved.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if saved.contains_key(&key) {
            return Ok(());
        }
        let backup = if path.is_file() {
            let n = self.rows().len();
            let name = format!("{turn}-{n}");
            std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
            std::fs::copy(path, self.dir.join(&name)).map_err(|e| format!("checkpoint: {e}"))?;
            Some(name)
        } else {
            None
        };
        self.append(&Row::Saved { turn, path: path.to_path_buf(), backup }).map_err(|e| format!("checkpoint: {e}"))?;
        saved.insert(key, ());
        Ok(())
    }

    /// 아직 되돌리지 않은 턴들 (최근 순)
    pub fn turns(&self) -> Vec<TurnFiles> {
        let rows = self.rows();
        let rewound: Vec<u64> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Rewound { rewound } => Some(*rewound),
                _ => None,
            })
            .collect();
        let mut by_turn: BTreeMap<u64, Vec<PathBuf>> = BTreeMap::new();
        for r in rows {
            if let Row::Saved { turn, path, .. } = r
                && !rewound.contains(&turn)
            {
                let files = by_turn.entry(turn).or_default();
                if !files.contains(&path) {
                    files.push(path);
                }
            }
        }
        by_turn.into_iter().rev().map(|(turn, files)| TurnFiles { turn, files }).collect()
    }

    /// `from` 턴부터 최근까지 (없으면 가장 최근 턴 하나) 되돌린다. 되돌린 (턴, 파일, 결과) 줄을 돌려준다.
    pub fn rewind(&self, from: Option<u64>) -> Result<Vec<String>, String> {
        let pending = self.turns();
        let targets: Vec<u64> = match from {
            Some(t) => pending.iter().map(|p| p.turn).filter(|x| *x >= t).collect(),
            None => pending.first().map(|p| p.turn).into_iter().collect(),
        };
        if targets.is_empty() {
            return Err("nothing to rewind".into());
        }
        let rows = self.rows();
        let mut out = Vec::new();
        // 최근 턴부터, 턴 안에서는 남긴 순서의 반대로
        for turn in targets.iter().copied() {
            for r in rows.iter().rev() {
                let Row::Saved { turn: t, path, backup } = r else { continue };
                if *t != turn {
                    continue;
                }
                let result = match backup {
                    Some(b) => std::fs::copy(self.dir.join(b), path).map(|_| "restored"),
                    None => std::fs::remove_file(path).map(|_| "removed (was new)").or_else(|e| {
                        if e.kind() == std::io::ErrorKind::NotFound { Ok("already gone") } else { Err(e) }
                    }),
                };
                out.push(match result {
                    Ok(what) => format!("turn {turn} · {} {what}", path.display()),
                    Err(e) => format!("! turn {turn} · {}: {e}", path.display()),
                });
            }
            self.append(&Row::Rewound { rewound: turn }).map_err(|e| e.to_string())?;
        }
        self.saved.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-wb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn unsent_notes_survive_reopening_the_session() {
        let d = temp("notes");
        let wb = Workbench::new(&d);
        wb.note("rewound a.txt".into());
        assert_eq!(Workbench::new(&d).take_notes(), ["rewound a.txt"], "다시 열어도 남는다");
        assert!(Workbench::new(&d).take_notes().is_empty(), "보낸 알림은 다시 붙지 않는다");
    }

    #[test]
    fn fresh_check_needs_a_read_and_no_change_since() {
        let d = temp("fresh");
        let wb = Workbench::new(&d.join("s"));
        let f = d.join("a.txt");
        assert!(wb.check_fresh(&f).is_ok(), "없는 파일은 새로 만든다");
        std::fs::write(&f, "one").unwrap();
        assert!(wb.check_fresh(&f).unwrap_err().contains("not read"));
        wb.remember(&f);
        assert!(wb.check_fresh(&f).is_ok());
        std::fs::write(&f, "changed by shell").unwrap();
        assert!(wb.check_fresh(&f).unwrap_err().contains("changed since"));
    }

    #[test]
    fn rewind_restores_latest_turn_then_older() {
        let d = temp("rewind");
        let wb = Workbench::new(&d.join("s"));
        let (a, b) = (d.join("a.txt"), d.join("b.txt"));
        std::fs::write(&a, "v0").unwrap();
        wb.checkpoints.set_turn(1);
        wb.checkpoints.save(&a).unwrap();
        std::fs::write(&a, "v1").unwrap();
        wb.checkpoints.save(&a).unwrap();
        std::fs::write(&a, "v1b").unwrap();
        wb.checkpoints.set_turn(2);
        wb.checkpoints.save(&a).unwrap();
        std::fs::write(&a, "v2").unwrap();
        wb.checkpoints.save(&b).unwrap();
        std::fs::write(&b, "new").unwrap();
        assert_eq!(wb.checkpoints.turns().iter().map(|t| t.turn).collect::<Vec<_>>(), [2, 1]);

        let lines = wb.checkpoints.rewind(None).unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1b", "2턴 전으로");
        assert!(!b.exists(), "2턴에 새로 만든 파일은 지운다");

        // 세션을 다시 열어도 기록이 남아 있다
        let again = Workbench::new(&d.join("s"));
        assert_eq!(again.checkpoints.turns().iter().map(|t| t.turn).collect::<Vec<_>>(), [1]);
        again.checkpoints.rewind(Some(1)).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v0", "1턴에 처음 바꾸기 전 모습");
        assert!(again.checkpoints.rewind(None).is_err());
    }
}
