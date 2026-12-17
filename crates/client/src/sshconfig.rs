//! Parse ~/.ssh/config and import it as host config candidates (common fields only, wildcard Host entries ignored).

use serde::Serialize;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SshConfigEntry {
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity_file: String,
    pub proxy_jump: String,
}

pub fn parse(text: &str) -> Vec<SshConfigEntry> {
    let mut out: Vec<SshConfigEntry> = vec![];
    let mut cur: Vec<SshConfigEntry> = vec![];
    let mut in_match = false;
    let flush = |cur: &mut Vec<SshConfigEntry>, out: &mut Vec<SshConfigEntry>| {
        out.append(cur);
    };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k.trim().to_lowercase(), v.trim().trim_start_matches('=').trim()),
            None => continue,
        };
        let v = v.trim_matches('"').to_string();
        match k.as_str() {
            "host" => {
                flush(&mut cur, &mut out);
                in_match = false;
                for alias in v.split_whitespace() {
                    if alias.contains('*') || alias.contains('?') || alias.starts_with('!') {
                        continue;
                    }
                    cur.push(SshConfigEntry {
                        alias: alias.to_string(),
                        host: alias.to_string(),
                        port: 22,
                        ..Default::default()
                    });
                }
            }
            "match" => {
                flush(&mut cur, &mut out);
                in_match = true;
            }
            _ if in_match => {}
            "hostname" => cur.iter_mut().for_each(|e| e.host = v.clone()),
            "port" => cur
                .iter_mut()
                .for_each(|e| e.port = v.parse().unwrap_or(22)),
            "user" => cur.iter_mut().for_each(|e| e.user = v.clone()),
            "identityfile" => cur.iter_mut().for_each(|e| {
                if e.identity_file.is_empty() {
                    e.identity_file = expand_home(&v);
                }
            }),
            "proxyjump" => cur.iter_mut().for_each(|e| e.proxy_jump = v.clone()),
            _ => {}
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn expand_home(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest).display().to_string();
        }
    }
    p.to_string()
}

/// Resolved `IdentityAgent` directive from `~/.ssh/config` for a target host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityAgentSpec {
    None,
    EnvVar(String),
    SocketPath(String),
}

fn host_pattern_matches(pattern: &str, target: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    // Simple glob match supporting `*` and `?` (matching OpenSSH `Host` patterns)
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = target.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn host_list_matches(patterns: &str, target: &str) -> bool {
    let mut matched = false;
    for tok in patterns.split_whitespace() {
        if let Some(neg) = tok.strip_prefix('!') {
            if host_pattern_matches(neg, target) {
                return false;
            }
        } else if host_pattern_matches(tok, target) {
            matched = true;
        }
    }
    matched
}

/// Resolve the first matching `IdentityAgent` directive in an OpenSSH config file (per ssh_config(5) first-match-wins).
pub fn resolve_identity_agent(text: &str, target_host: &str) -> Option<IdentityAgentSpec> {
    let mut active = true; // directives before the first Host apply globally
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k.trim().to_lowercase(), v.trim().trim_start_matches('=').trim()),
            None => continue,
        };
        match k.as_str() {
            "host" => active = host_list_matches(v, target_host),
            "match" => active = false,
            "identityagent" if active => {
                let unquoted = v.trim_matches('"').trim_matches('\'').trim();
                if unquoted.eq_ignore_ascii_case("none") {
                    return Some(IdentityAgentSpec::None);
                }
                if unquoted == "SSH_AUTH_SOCK" {
                    return Some(IdentityAgentSpec::EnvVar("SSH_AUTH_SOCK".into()));
                }
                if let Some(env_name) = unquoted.strip_prefix('$') {
                    let name = env_name.trim_matches(|c| c == '{' || c == '}');
                    if !name.is_empty() {
                        return Some(IdentityAgentSpec::EnvVar(name.to_string()));
                    }
                }
                if !unquoted.is_empty() {
                    return Some(IdentityAgentSpec::SocketPath(expand_home(unquoted)));
                }
            }
            _ => {}
        }
    }
    None
}

/// Load `IdentityAgent` for `target_host` from `~/.ssh/config`, if configured.
pub fn identity_agent_for(target_host: &str) -> Option<IdentityAgentSpec> {
    let home = dirs::home_dir()?;
    let text = std::fs::read_to_string(home.join(".ssh").join("config")).ok()?;
    resolve_identity_agent(&text, target_host)
}

pub fn load_default() -> Vec<SshConfigEntry> {
    let Some(home) = dirs::home_dir() else {
        return vec![];
    };
    std::fs::read_to_string(home.join(".ssh").join("config"))
        .map(|s| parse(&s))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic() {
        let cfg = "Host *\n  ServerAliveInterval 30\n\nHost dev dev2\n  HostName 10.0.0.5\n  Port 2222\n  User alice\n  IdentityFile /k/id\n  ProxyJump bastion\n\nHost bastion\n  HostName b.example.com\n";
        let v = parse(cfg);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].alias, "dev");
        assert_eq!(v[1].alias, "dev2");
        assert_eq!(v[0].host, "10.0.0.5");
        assert_eq!(v[0].port, 2222);
        assert_eq!(v[0].proxy_jump, "bastion");
        assert_eq!(v[2].host, "b.example.com");
        assert_eq!(v[2].port, 22);
    }

    #[test]
    fn resolve_identity_agent_handles_1password_wildcard_and_none() {
        let cfg = r#"
Host no-agent.internal
  IdentityAgent none

Host *.prod.example.com !bastion.prod.example.com
  IdentityAgent $CUSTOM_SOCK

Host *
  IdentityAgent "~/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"
"#;
        assert_eq!(
            resolve_identity_agent(cfg, "no-agent.internal"),
            Some(IdentityAgentSpec::None)
        );
        assert_eq!(
            resolve_identity_agent(cfg, "app.prod.example.com"),
            Some(IdentityAgentSpec::EnvVar("CUSTOM_SOCK".into()))
        );
        match resolve_identity_agent(cfg, "bastion.prod.example.com") {
            Some(IdentityAgentSpec::SocketPath(p)) => {
                assert!(p.ends_with("2BUA8C4S2C.com.1password/t/agent.sock"), "unexpected path: {p}");
            }
            other => panic!("expected SocketPath, got {other:?}"),
        }
    }
}
