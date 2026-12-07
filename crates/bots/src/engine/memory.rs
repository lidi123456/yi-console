//! Engine lifecycle integration for transparent Bot Markdown files (`SOUL.md`, `MEMORY.md`,
//! monthly task journals, external audit/undo history, anti-silent-delete reconciliation,
//! and overnight tool-free Memory Tidy-Up).

use super::helpers::now_ms;
use super::{Engine, TurnTrust};
use crate::config::BotConfig;
use crate::memory_files::{self, TidyUpOutcome};
use anyhow::Result;
use serde_json::{json, Value};

const TIDY_NIGHT_COOLDOWN_MS: i64 = 18 * 3_600_000;
const TIDY_WEEK_COOLDOWN_MS: i64 = 6 * 86_400_000;

fn is_invalid_utf8_err(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::InvalidData)
}

impl Engine {
    fn mem_kv_ns(bot_id: &str) -> String {
        format!("bot:{bot_id}")
    }

    pub(super) fn mark_memory_updated(&self, bot_id: &str, new_memory_md: &str) {
        let sha = memory_files::sha256_hex(new_memory_md);
        {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            rt.memory_baseline = Some(new_memory_md.to_string());
            rt.memory_sha = Some(sha);
        }
        let _ = self.store.kv_set(&Self::mem_kv_ns(bot_id), "memory_dirty", Some("1"));
    }

    pub(super) fn mark_soul_updated(&self, bot_id: &str, new_soul_md: &str) {
        let mut bots = self.bots.lock().unwrap();
        let rt = bots.entry(bot_id.into()).or_default();
        rt.soul_baseline = Some(new_soul_md.to_string());
        // Clear `soul_sha` so the next turn pushes `<soul-updated>` automatically.
        rt.soul_sha = None;
    }

    /// Reconcile `SOUL.md` and `MEMORY.md` at the end of a Bot turn:
    /// - restores unauthorized CLI edits/deletions/symlink replacements of `SOUL.md`,
    /// - restores deleted `MEMORY.md` or silently deleted baseline lines,
    /// - tags non-owner additions with `· from:`, strips secrets, and records external audit history.
    pub(super) fn reconcile_bot_memory_after_turn(&self, bot_id: &str, trust: TurnTrust) {
        let Ok(row) = self.store.bot(bot_id) else {
            return;
        };
        let data_dir = self.backend.data_dir();
        let home = memory_files::bot_home_dir(&data_dir, &row.config);
        let lock = memory_files::bot_memory_lock(bot_id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        // Verify Bot home itself is a real directory inside `data_dir` (not a symlink) before touching files.
        if memory_files::ensure_safe_bot_path(&data_dir, &home).is_err()
            || memory_files::ensure_safe_bot_path(&home, &home).is_err()
        {
            return;
        }
        let mut any_changed = false;
        let mut receipt: Option<(String, Option<String>, u32)> = None;

        // 1. Protect `SOUL.md` (owner-owned identity) against Bot CLI tampering, deletion, corruption, or symlink swap.
        let soul_baseline = {
            let bots = self.bots.lock().unwrap();
            bots.get(bot_id).and_then(|rt| rt.soul_baseline.clone())
        };
        let soul_path = home.join("SOUL.md");
        let soul_is_symlink = std::fs::symlink_metadata(&soul_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if soul_is_symlink {
            if let Some(base_soul) = soul_baseline.as_deref() {
                let _ = std::fs::remove_file(&soul_path);
                if memory_files::ensure_safe_bot_path(&home, &soul_path).is_ok()
                    && memory_files::write_atomic(&soul_path, base_soul, false).is_ok()
                {
                    let _ = memory_files::record_history_unlocked(
                        &data_dir,
                        bot_id,
                        "SOUL.md",
                        "bot",
                        "Restored SOUL.md after symlink replacement",
                        base_soul,
                        base_soul,
                    );
                    any_changed = true;
                }
            }
        } else {
            match memory_files::read_bot_file_safe(&home, "SOUL.md") {
                Ok(disk_soul_opt) => match (soul_baseline, disk_soul_opt) {
                    (Some(base_soul), None) => {
                        if memory_files::ensure_safe_bot_path(&home, &soul_path).is_ok()
                            && memory_files::write_atomic(&soul_path, &base_soul, false).is_ok()
                        {
                            let _ = memory_files::record_history_unlocked(
                                &data_dir,
                                bot_id,
                                "SOUL.md",
                                "bot",
                                "Restored deleted SOUL.md",
                                &base_soul,
                                &base_soul,
                            );
                            any_changed = true;
                        }
                    }
                    (Some(base_soul), Some(disk_soul)) if disk_soul != base_soul => {
                        if memory_files::ensure_safe_bot_path(&home, &soul_path).is_ok()
                            && memory_files::write_atomic(&soul_path, &base_soul, false).is_ok()
                        {
                            let _ = memory_files::record_history_unlocked(
                                &data_dir,
                                bot_id,
                                "SOUL.md",
                                "bot",
                                "Reverted unauthorized Bot edit to SOUL.md",
                                &base_soul,
                                &base_soul,
                            );
                            any_changed = true;
                        }
                    }
                    (None, Some(disk_soul)) => {
                        let mut bots = self.bots.lock().unwrap();
                        let rt = bots.entry(bot_id.into()).or_default();
                        rt.soul_baseline = Some(disk_soul.clone());
                        if rt.soul_sha.is_none() {
                            rt.soul_sha = Some(memory_files::sha256_hex(&disk_soul));
                        }
                    }
                    _ => {}
                },
                Err(err) if is_invalid_utf8_err(&err) => {
                    if let Some(base_soul) = soul_baseline.as_deref() {
                        if memory_files::ensure_safe_bot_path(&home, &soul_path).is_ok()
                            && memory_files::write_atomic(&soul_path, base_soul, false).is_ok()
                        {
                            let _ = memory_files::record_history_unlocked(
                                &data_dir,
                                bot_id,
                                "SOUL.md",
                                "bot",
                                "Restored SOUL.md after non-UTF-8 corruption",
                                base_soul,
                                base_soul,
                            );
                            any_changed = true;
                        }
                    }
                }
                Err(_) => {}
            }
        }

        // 2. Reconcile `MEMORY.md` (handle deletion, non-UTF-8 corruption, & symlink swap cleanly).
        let mem_path = home.join("MEMORY.md");
        let mem_baseline = {
            let bots = self.bots.lock().unwrap();
            bots.get(bot_id).and_then(|rt| rt.memory_baseline.clone())
        };
        let mem_is_symlink = std::fs::symlink_metadata(&mem_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        enum MemDiskState {
            Present(String),
            RestoreVerbatim(&'static str),
            Skip,
        }
        let mem_disk_state = if mem_is_symlink {
            if mem_baseline.is_some() {
                let _ = std::fs::remove_file(&mem_path);
                MemDiskState::RestoreVerbatim("Restored MEMORY.md after symlink replacement")
            } else {
                MemDiskState::Skip
            }
        } else {
            match memory_files::read_bot_file_safe(&home, "MEMORY.md") {
                Ok(Some(content)) => MemDiskState::Present(content),
                Ok(None) => MemDiskState::RestoreVerbatim("Restored deleted MEMORY.md"),
                Err(err) if is_invalid_utf8_err(&err) => {
                    MemDiskState::RestoreVerbatim("Restored MEMORY.md after non-UTF-8 corruption")
                }
                Err(_) => MemDiskState::Skip,
            }
        };

        match (mem_baseline, mem_disk_state) {
            (None, MemDiskState::Present(disk)) => {
                let mut bots = self.bots.lock().unwrap();
                let rt = bots.entry(bot_id.into()).or_default();
                rt.memory_baseline = Some(disk.clone());
                rt.memory_sha = Some(memory_files::sha256_hex(&disk));
            }
            (Some(base), MemDiskState::RestoreVerbatim(reason)) => {
                if !base.is_empty()
                    && memory_files::ensure_safe_bot_path(&home, &mem_path).is_ok()
                    && memory_files::write_atomic(&mem_path, &base, false).is_ok()
                {
                    let _ = memory_files::record_history_unlocked(
                        &data_dir,
                        bot_id,
                        "MEMORY.md",
                        "bot",
                        reason,
                        &base,
                        &base,
                    );
                    self.mark_memory_updated(bot_id, &base);
                    any_changed = true;
                }
            }
            (Some(base), MemDiskState::Present(disk)) if base != disk => {
                let provenance = if trust == TurnTrust::Owner {
                    None
                } else {
                    Some(trust.memory_source())
                };
                if let Some((final_text, added, restored, stripped_secrets)) =
                    memory_files::reconcile_turn_memory(&base, &disk, provenance)
                {
                    let write_ok = if final_text != disk {
                        memory_files::ensure_safe_bot_path(&home, &mem_path).is_ok()
                            && memory_files::write_atomic(&mem_path, &final_text, false).is_ok()
                    } else {
                        true
                    };
                    if write_ok {
                        let summary = if restored > 0 && added > 0 {
                            format!("Bot updated MEMORY.md (+{added} added, {restored} deleted line(s) restored)")
                        } else if restored > 0 {
                            format!("Restored {restored} silently deleted line(s) in MEMORY.md")
                        } else if added > 0 {
                            format!("Bot added {added} fact(s) to MEMORY.md")
                        } else if stripped_secrets > 0 {
                            "Sanitized secret-like text from MEMORY.md".to_string()
                        } else {
                            "Bot edited MEMORY.md".to_string()
                        };
                        let undo_id = memory_files::record_history_unlocked(
                            &data_dir,
                            bot_id,
                            "MEMORY.md",
                            "bot",
                            &summary,
                            &base,
                            &final_text,
                        )
                        .ok();
                        self.mark_memory_updated(bot_id, &final_text);
                        if added > 0 {
                            receipt = Some((summary, undo_id, added));
                        }
                        any_changed = true;
                    }
                }
            }
            _ => {}
        }
        drop(_guard);

        if let Some((summary, undo_id, added)) = receipt {
            if let Some(s) = row.session {
                let _ = self.backend.emit_session_event(
                    &s.session_id,
                    yi_proto::EventBody::BotMemoryReceipt {
                        bot_id: bot_id.into(),
                        action: "saved".into(),
                        summary,
                        undo_id,
                        added: Some(added),
                        removed: None,
                        merged: None,
                        archived: None,
                    },
                );
            }
        }
        if any_changed {
            self.changed();
        }
    }

    pub(super) fn journal_task_completion(&self, bot_id: &str, task_id: &str, state: &str, title: &str, summary: &str) {
        let Ok(row) = self.store.bot(bot_id) else {
            return;
        };
        let _ = memory_files::append_task_journal(&self.backend.data_dir(), &row.config, task_id, state, title, summary);
    }

    /// Overnight tool-free Memory Tidy-Up gated on enabled + 03:00–08:00 local window + idle + dirty.
    pub(super) fn maybe_run_overnight_tidy_up(&self, c: &BotConfig) {
        if !c.tidy_up.enabled {
            return;
        }
        if !memory_files::in_overnight_tidy_window(&c.id) {
            return;
        }
        let is_idle = {
            let bots = self.bots.lock().unwrap();
            bots.get(&c.id)
                .map(|rt| {
                    !rt.sending
                        && !rt.starting
                        && !rt.compacting
                        && rt.status.as_deref().unwrap_or("idle") == "idle"
                })
                .unwrap_or(true)
        };
        if !is_idle {
            return;
        }
        let ns = Self::mem_kv_ns(&c.id);
        let dirty = self.store.kv_get(&ns, "memory_dirty").ok().flatten().as_deref() == Some("1");
        if !dirty {
            return;
        }
        let last_run: i64 = self
            .store
            .kv_get(&ns, "tidy_last_run_at")
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let cooldown = if c.tidy_up.schedule == "week" {
            TIDY_WEEK_COOLDOWN_MS
        } else {
            TIDY_NIGHT_COOLDOWN_MS
        };
        if now_ms() - last_run < cooldown {
            return;
        }
        let _ = self.execute_bot_tidy_up(&c.id);
    }

    pub(super) fn execute_bot_tidy_up(&self, bot_id: &str) -> Result<TidyUpOutcome> {
        let row = self.store.bot(bot_id)?;
        let legacy = self.store.memories(bot_id, None).unwrap_or_default();
        let outcome = {
            let lock = memory_files::bot_memory_lock(bot_id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = memory_files::ensure_bot_files_unlocked(&self.backend.data_dir(), &row.config, &legacy)?;
            let (outcome, fresh_mem) = memory_files::run_tidy_up_unlocked(&self.backend.data_dir(), &row.config)?;
            if let Some(mem_md) = fresh_mem {
                let mut bots = self.bots.lock().unwrap();
                let rt = bots.entry(bot_id.into()).or_default();
                rt.memory_baseline = Some(mem_md);
                // Clear memory_sha so next turn hot-syncs the tidied MEMORY.md cleanly
                rt.memory_sha = None;
            }
            outcome
        };
        let ns = Self::mem_kv_ns(bot_id);
        let now = now_ms();
        let _ = self.store.kv_set(&ns, "tidy_last_run_at", Some(&now.to_string()));
        let _ = self.store.kv_set(&ns, "tidy_last_summary", Some(&outcome.summary));
        let _ = self.store.kv_set(&ns, "memory_dirty", Some("0"));
        // Always overwrite `tidy_last_undo_id` (clearing stale undo targets when tidy-up made no changes).
        let _ = self.store.kv_set(&ns, "tidy_last_undo_id", outcome.undo_id.as_deref());
        if outcome.changed {
            if let Some(s) = row.session {
                let _ = self.backend.emit_session_event(
                    &s.session_id,
                    yi_proto::EventBody::BotMemoryReceipt {
                        bot_id: bot_id.into(),
                        action: "tidy_up".into(),
                        summary: outcome.summary.clone(),
                        undo_id: outcome.undo_id.clone(),
                        added: None,
                        removed: None,
                        merged: Some(outcome.merged),
                        archived: Some(outcome.archived + outcome.journaled),
                    },
                );
            }
        }
        self.changed();
        Ok(outcome)
    }

    pub(super) fn cmd_bots_memory_files(&self, bot_id: &str) -> Result<Value> {
        let row = self.store.bot(bot_id)?;
        let legacy = self.store.memories(bot_id, None).unwrap_or_default();
        let ns = Self::mem_kv_ns(bot_id);
        let last_at = self
            .store
            .kv_get(&ns, "tidy_last_run_at")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i64>().ok());
        let last_summary = self.store.kv_get(&ns, "tidy_last_summary").ok().flatten();
        let last_undo = self.store.kv_get(&ns, "tidy_last_undo_id").ok().flatten();
        let dirty = self.store.kv_get(&ns, "memory_dirty").ok().flatten().as_deref() == Some("1");
        memory_files::inspect_bot_memory_files(
            &self.backend.data_dir(),
            &row.config,
            &legacy,
            last_at,
            last_summary,
            last_undo,
            dirty,
        )
    }

    pub(super) fn cmd_bots_save_soul(&self, bot_id: &str, content: &str) -> Result<Value> {
        let row = self.store.bot(bot_id)?;
        let legacy = self.store.memories(bot_id, None).unwrap_or_default();
        let undo_id = {
            let lock = memory_files::bot_memory_lock(bot_id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = memory_files::ensure_bot_files_unlocked(&self.backend.data_dir(), &row.config, &legacy)?;
            let undo_id = memory_files::save_bot_file_unlocked(
                &self.backend.data_dir(),
                &row.config,
                "SOUL.md",
                content,
                "owner",
                "Owner edited SOUL.md",
            )?;
            self.mark_soul_updated(bot_id, content);
            undo_id
        };
        self.changed();
        Ok(json!({ "ok": true, "undoId": undo_id }))
    }

    pub(super) fn cmd_bots_save_memory_file(&self, bot_id: &str, file: &str, content: &str) -> Result<Value> {
        let file = file.trim();
        let row = self.store.bot(bot_id)?;
        let legacy = self.store.memories(bot_id, None).unwrap_or_default();
        let undo_id = {
            let lock = memory_files::bot_memory_lock(bot_id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = memory_files::ensure_bot_files_unlocked(&self.backend.data_dir(), &row.config, &legacy)?;
            let undo_id = memory_files::save_bot_file_unlocked(
                &self.backend.data_dir(),
                &row.config,
                file,
                content,
                "owner",
                &format!("Owner edited {file}"),
            )?;
            if file == "MEMORY.md" {
                let mut bots = self.bots.lock().unwrap();
                let rt = bots.entry(bot_id.into()).or_default();
                rt.memory_baseline = Some(content.to_string());
                rt.memory_sha = None; // force hot-sync on next turn
            } else if file == "SOUL.md" {
                self.mark_soul_updated(bot_id, content);
            }
            undo_id
        };
        if file == "MEMORY.md" {
            let _ = self.store.kv_set(&Self::mem_kv_ns(bot_id), "memory_dirty", Some("1"));
        }
        self.changed();
        Ok(json!({ "ok": true, "undoId": undo_id }))
    }

    pub(super) fn cmd_bots_memory_undo(&self, bot_id: &str, undo_id: &str) -> Result<Value> {
        let row = self.store.bot(bot_id)?;
        let restored = {
            let lock = memory_files::bot_memory_lock(bot_id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (restored, fresh_content) =
                memory_files::undo_history_unlocked(&self.backend.data_dir(), &row.config, undo_id)?;
            if restored == "MEMORY.md" {
                let mut bots = self.bots.lock().unwrap();
                let rt = bots.entry(bot_id.into()).or_default();
                rt.memory_baseline = Some(fresh_content);
                rt.memory_sha = None;
            } else if restored == "SOUL.md" {
                let mut bots = self.bots.lock().unwrap();
                let rt = bots.entry(bot_id.into()).or_default();
                rt.soul_baseline = Some(fresh_content);
                rt.soul_sha = None;
            }
            restored
        };
        let ns = Self::mem_kv_ns(bot_id);
        if self
            .store
            .kv_get(&ns, "tidy_last_undo_id")
            .ok()
            .flatten()
            .as_deref()
            == Some(undo_id)
        {
            let _ = self.store.kv_set(&ns, "tidy_last_undo_id", None);
        }
        self.changed();
        Ok(json!({ "ok": true, "restoredFile": restored }))
    }
}
