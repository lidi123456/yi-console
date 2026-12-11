use super::*;

/// Terminal sessions wait for the page to report its real size before starting (up to 3 s): starting at a default size and resizing right after
/// makes full-screen programs like cursor-agent and Claude Code redraw by clearing at the old width, leaving ghost artifacts
pub(super) async fn start_when_sized(mut spec: StartSpec, em: Emitter, mut rx: mpsc::UnboundedReceiver<AdapterCmd>) {
    let mut early = vec![];
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            cmd = rx.recv() => match cmd {
                Some(AdapterCmd::PtyResize { cols, rows }) => {
                    spec.cols = cols;
                    spec.rows = rows;
                    break;
                }
                Some(AdapterCmd::Kill) | None => return em.exited(None),
                Some(other) => early.push(other),
            },
        }
    }
    let (tx, rx2) = mpsc::unbounded_channel();
    for c in early {
        let _ = tx.send(c);
    }
    tokio::spawn(async move {
        while let Some(c) = rx.recv().await {
            if tx.send(c).is_err() {
                break;
            }
        }
    });
    adapters::start(spec, em, rx2);
}

impl Hub {
    /// Which tool session a Codex / Cursor / Kiro terminal session is on (they can't be given an id at launch the way
    /// Claude's --session-id does). Runs before restarting, before switching to chat mode, before "continue with another
    /// tool", and every minute while running (`track_terminal_sessions`, so the id survives a daemon restart).
    /// Codex and Kiro are matched to this session's own process runs (`TermRun`): Codex by when the rollout was created
    /// (`codex_owners`), Kiro by the pid in its .lock (`kiro_owned`). Either may move the id to a newer session the same
    /// process opened (Codex /new). With no match the recorded id stays. Cursor, and sessions with no recorded runs
    /// (from before a daemon restart), fall back to the newest session in the same directory, only while no id is recorded
    pub async fn guess_terminal_session(&self, id: &str) {
        let Ok(rt) = self.get(id) else { return };
        let info = rt.info.lock().unwrap().clone();
        if info.mode != SessionMode::Terminal
            || !matches!(
                info.tool,
                ToolKind::Codex | ToolKind::Cursor | ToolKind::Kiro | ToolKind::Antigravity | ToolKind::Opencode
            )
        {
            return;
        }
        let own_runs = rt.proc.lock().unwrap().runs.clone();
        // Ids held by other sessions
        let mut others: Vec<RunRef> = vec![];
        let mut taken: HashSet<String> = HashSet::new();
        let all_sessions: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for r in all_sessions {
            let i = r.info.lock().unwrap().clone();
            if i.id == info.id {
                continue;
            }
            if let Some(e) = &i.external_id {
                taken.insert(e.clone());
            }
            if i.tool == info.tool && i.mode == SessionMode::Terminal {
                others.extend(r.proc.lock().unwrap().runs.iter().map(|run| RunRef {
                    sid: i.id.clone(),
                    cwd: norm_cwd(&i.cwd),
                    run: run.clone(),
                }));
            }
        }
        let pick = if matches!(info.tool, ToolKind::Cursor | ToolKind::Antigravity | ToolKind::Opencode) || own_runs.is_empty() {
            if info.external_id.is_some() {
                return;
            }
            self.newest_in_dir(&info, &taken).await
        } else {
            let cwd = norm_cwd(&info.cwd);
            let mine: Vec<RunRef> =
                own_runs.iter().map(|run| RunRef { sid: info.id.clone(), cwd: cwd.clone(), run: run.clone() }).collect();
            let owned: Vec<crate::history::TermCandidate> = if info.tool == ToolKind::Codex {
                let since = own_runs.iter().map(|r| r.start).min().unwrap_or(0) - 60_000;
                let cands = tokio::task::spawn_blocking(move || crate::history::codex_term_candidates(since))
                    .await
                    .unwrap_or_default();
                let all: Vec<RunRef> = mine.into_iter().chain(others).collect();
                let owners = codex_owners(&all, &cands);
                cands.into_iter().filter(|c| owners.get(&c.id) == Some(&info.id)).collect()
            } else {
                let pids: HashSet<u32> = own_runs.iter().flat_map(|r| r.pids.iter().copied()).collect();
                if pids.is_empty() {
                    return;
                }
                let cands = tokio::task::spawn_blocking(move || crate::history::kiro_term_candidates(&pids))
                    .await
                    .unwrap_or_default();
                kiro_owned(&mine, &cands)
            };
            owned.into_iter().filter(|c| !taken.contains(&c.id)).max_by_key(|c| c.updated).map(|c| c.id)
        };
        if let Some(ext) = pick.filter(|e| info.external_id.as_deref() != Some(e.as_str())) {
            crate::info!("terminal session {id} matched {} session {ext} (was {:?})", info.tool.as_str(), info.external_id);
            self.set_external_id(id, &ext);
        }
    }

    /// The old rule: newest tool session in the same directory, used since this session was created and not claimed elsewhere
    async fn newest_in_dir(&self, info: &SessionInfo, taken: &HashSet<String>) -> Option<String> {
        let settings = self.settings.read().unwrap().clone();
        let list = crate::history::list(Some(info.tool), &settings, Some(&self.accounts)).await;
        let cwd = norm_cwd(&info.cwd);
        list.into_iter()
            .filter(|h| norm_cwd(&h.cwd) == cwd && h.updated_at >= info.created_at - 10_000 && !taken.contains(&h.id))
            .max_by_key(|h| h.updated_at)
            .map(|h| h.id)
    }

    /// Every minute: keep the tool session id of running Codex / Kiro terminal sessions current
    pub async fn track_terminal_sessions(&self) {
        let ids: Vec<String> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|rt| self.running_tx(rt).is_some())
            .filter_map(|rt| {
                let i = rt.info.lock().unwrap();
                (i.mode == SessionMode::Terminal && matches!(i.tool, ToolKind::Codex | ToolKind::Kiro)).then(|| i.id.clone())
            })
            .collect();
        for id in ids {
            self.guess_terminal_session(&id).await;
        }
    }

    /// Process tree sampled by the pty adapter (Kiro)
    pub(super) fn note_pids(&self, sid: &str, gen: u64, pids: Vec<u32>) {
        if let Ok(rt) = self.get(sid) {
            if let Some(r) = rt.proc.lock().unwrap().runs.iter_mut().find(|r| r.gen == gen) {
                r.pids.extend(pids);
            }
        }
    }
}

/// Directory key for matching: separators unified, no trailing slash, case-insensitive
pub(super) fn norm_cwd(p: &str) -> String {
    p.trim_start_matches(r"\\?\").replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// A terminal run with the session it belongs to
#[derive(Debug, Clone)]
pub(crate) struct RunRef {
    pub(super) sid: String,
    pub(super) cwd: String,
    pub(super) run: TermRun,
}

/// How long after our launch the Codex TUI writes its session_meta (measured 2-4 s on Windows, plus the wait for the first resize)
const CODEX_START_WINDOW: i64 = 30_000;

/// Codex: which Yi session created each rollout (candidate id -> session id). A rollout's creation time falls inside a
/// run of exactly one process in that directory, or right after the start of exactly one run that hasn't been given its
/// startup session yet (each fresh TUI creates one at startup; `codex resume` runs create none). Anything ambiguous,
/// such as two sessions launched in the same directory within the window, stays unassigned
pub(crate) fn codex_owners(runs: &[RunRef], cands: &[crate::history::TermCandidate]) -> HashMap<String, String> {
    let mut cands: Vec<&crate::history::TermCandidate> = cands.iter().collect();
    cands.sort_by_key(|c| c.started);
    let mut started: HashSet<usize> = (0..runs.len()).filter(|&i| runs[i].run.resumed).collect();
    let mut out = HashMap::new();
    for c in cands {
        let cwd = norm_cwd(&c.cwd);
        let running: Vec<usize> = (0..runs.len())
            .filter(|&i| {
                let r = &runs[i];
                r.cwd == cwd && r.run.start <= c.started + 1000 && r.run.end.map_or(true, |e| c.started <= e + 2000)
            })
            .collect();
        let fresh: Vec<usize> = running
            .iter()
            .copied()
            .filter(|&i| !started.contains(&i) && c.started - runs[i].run.start <= CODEX_START_WINDOW)
            .collect();
        let owner = match fresh.as_slice() {
            [i] => {
                started.insert(*i);
                Some(*i)
            }
            [] => {
                let sids: HashSet<&str> = running.iter().map(|&i| runs[i].sid.as_str()).collect();
                (sids.len() == 1).then(|| running[0])
            }
            _ => None,
        };
        if let Some(i) = owner {
            out.insert(c.id.clone(), runs[i].sid.clone());
        }
    }
    out
}

/// Kiro: sessions whose .lock pid was in one of these runs' process trees while the run was alive
pub(crate) fn kiro_owned(runs: &[RunRef], cands: &[crate::history::TermCandidate]) -> Vec<crate::history::TermCandidate> {
    cands
        .iter()
        .filter(|c| {
            (c.cwd.is_empty() || runs.iter().any(|r| r.cwd == norm_cwd(&c.cwd)))
                && runs.iter().any(|r| {
                    // The pid was alive during the run, so a lock naming it that was written before the run ended is that process
                    // (after a daemon restart a reattached run may begin after the process started)
                    c.pid.is_some_and(|p| r.run.pids.contains(&p)) && r.run.end.map_or(true, |e| c.started <= e + 2000)
                })
        })
        .cloned()
        .collect()
}
