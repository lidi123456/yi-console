//! Devin CLI ACP session history (`devin acp --agent-type lister --process-model in-process`).

use crate::agents::AiAgent;
use yi_proto::AgentId;

pub(crate) const LISTER_ACP_ARGS: &[&str] = &[
    "acp",
    "--agent-type",
    "lister",
    "--process-model",
    "in-process",
];

pub(crate) fn lister_acp_args() -> Vec<String> {
    LISTER_ACP_ARGS.iter().map(|s| (*s).to_string()).collect()
}

pub(crate) async fn list_history(
    agent: &super::DevinAgent,
    ctx: &crate::history::HistoryListContext<'_>,
) -> crate::history::HistoryListContribution {
    let mut contrib = crate::history::HistoryListContribution::default();
    let Ok(program) = agent.resolve_program(ctx.settings) else {
        return contrib;
    };
    let devin_id = AgentId::builtin(super::ID);
    let resolved = ctx.accounts.and_then(|a| a.resolve(&devin_id, None));
    let account_key = resolved
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_else(|| "default".to_string());
    let cached_acp = ctx.store.and_then(|s| {
        s.load_history_acp_cache(super::ID, &account_key)
            .ok()
            .flatten()
    });
    let now = crate::util::now_ms();
    let cache_fresh = cached_acp
        .as_ref()
        .is_some_and(|(ts, _)| now.saturating_sub(*ts) < crate::history::ACP_CACHE_TTL_MS);

    if ctx.opts.local_only {
        if let Some((_, entries)) = cached_acp {
            contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
            contrib.from_cache = true;
        }
    } else if ctx.opts.cached_first && !ctx.opts.refresh {
        if let Some((_, entries)) = cached_acp {
            contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
            contrib.from_cache = true;
            if !cache_fresh {
                contrib.syncing = true;
            }
        } else {
            contrib.syncing = true;
        }
    } else {
        let env = resolved.as_ref().map(|r| r.env.clone()).unwrap_or_default();
        let unset = resolved
            .as_ref()
            .map(|r| r.env_unset.clone())
            .unwrap_or_default();
        let auth_method = resolved.and_then(|r| r.auth_method);
        let lister_args = lister_acp_args();
        if let Ok(entries) = crate::history::list_acp_singleflight(
            agent.id(),
            &account_key,
            &program,
            &lister_args,
            &env,
            &unset,
            auth_method.as_deref(),
            ctx.store,
        )
        .await
        {
            contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
        } else if let Some((_, entries)) = cached_acp {
            contrib.entries = entries.into_iter().map(|e| (e, None)).collect();
            contrib.from_cache = true;
        }
    }
    contrib
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lister_args_use_lister_agent_type_and_in_process_model() {
        assert_eq!(
            LISTER_ACP_ARGS,
            &["acp", "--agent-type", "lister", "--process-model", "in-process"]
        );
        assert_eq!(
            lister_acp_args(),
            vec!["acp", "--agent-type", "lister", "--process-model", "in-process"]
        );
    }
}
