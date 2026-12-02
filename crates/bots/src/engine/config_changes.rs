use super::helpers::{blocking, bot_instances, host_supports_computer_use, secret_keys};
use super::Engine;
use crate::config::{Accept, BotConfig, AI_TOOLS};
use crate::connectors::builtin::{self, APP_INSTANCE};
use crate::connectors::{self, package};
use crate::store::Instance;
use crate::tools;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use yi_proto::{error_codes, AppError};

// ---------- configuration changes a Bot asks for ----------

impl Engine {
    /// Connector instances as the UI and the Bots see them: secrets masked, the app notification first
    pub(super) fn instances_view(&self) -> Result<Value> {
        let manifests = self.manifests();
        let app = Instance { id: APP_INSTANCE.into(), connector_id: builtin::APP_NOTIFY.into(), name: "App".into(), config: json!({}), enabled: true };
        let list: Vec<Value> = std::iter::once(app)
            .chain(self.store.instances()?)
            .map(|mut i| {
                if let Some(m) = manifests.iter().find(|m| m.id == i.connector_id) {
                    i.config = connectors::redact(&m.config, &i.config);
                }
                serde_json::to_value(i).unwrap_or_default()
            })
            .collect();
        Ok(json!(list))
    }

    async fn host_entries(&self) -> Result<Vec<Value>> {
        let r = self.hub()?.call("hosts.list", json!({})).await?;
        Ok(r["hosts"].as_array().cloned().unwrap_or_default())
    }

    /// Check a configuration a Bot wants: the save rules, plus the hosts, connectors and instances it names. Returns the
    /// normalized configuration, the new instances with secrets taken out, errors and warnings
    pub(super) async fn check_draft(&self, a: &Value) -> Result<(Option<BotConfig>, Vec<Value>, Vec<String>, Vec<String>)> {
        let (mut errors, mut warnings) = (vec![], vec![]);
        let manifests = self.manifests();
        let mut new_refs: HashMap<String, String> = HashMap::new();
        let mut instances = vec![];
        for i in a["instances"].as_array().into_iter().flatten() {
            let r = i["ref"].as_str().unwrap_or("").to_string();
            let pid = i["connectorId"].as_str().unwrap_or("").to_string();
            if !r.starts_with("new:") {
                errors.push(format!("Instance ref must start with \"new:\": {r:?}"));
                continue;
            }
            let Some(m) = manifests.iter().find(|m| m.id == pid) else {
                errors.push(format!("{r}: no connector {pid:?} is installed (list_connectors)"));
                continue;
            };
            if m.singleton {
                errors.push(format!("{r}: connector {pid} has a single built-in instance ({APP_INSTANCE}); use that id"));
                continue;
            }
            let mut config = if i["config"].is_object() { i["config"].clone() } else { json!({}) };
            let props = m.config["properties"].as_object().cloned().unwrap_or_default();
            let secret = |k: &str| props.get(k).is_some_and(|p| p["x-secret"] == true);
            if let Some(obj) = config.as_object_mut() {
                let given: Vec<String> = obj.keys().filter(|k| secret(k)).cloned().collect();
                for k in given {
                    obj.remove(&k);
                    warnings.push(format!("{r}: secret field {k} was dropped; the owner fills it in"));
                }
                for k in obj.keys() {
                    if !props.contains_key(k) {
                        warnings.push(format!("{r}: {pid} has no setting {k}"));
                    }
                }
            }
            for req in m.config["required"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                if !secret(req) && config.get(req).map_or(true, |v| v.is_null() || v.as_str() == Some("")) {
                    errors.push(format!("{r}: missing required setting {req}"));
                }
            }
            if pid == builtin::CRON {
                if let Err(e) = connectors::cron::Cron::parse(config["schedule"].as_str().unwrap_or("")) {
                    errors.push(format!("{r}: {e:#}"));
                }
            }
            new_refs.insert(r.clone(), pid.clone());
            instances.push(json!({"ref": r, "connectorId": pid, "name": i["name"].as_str().unwrap_or(""), "config": config}));
        }

        // Serde ignores unknown keys: name them, or a misplaced field passes silently
        let mut unknown = vec![];
        tools::unknown_keys(&tools::draft(), &a["draft"], "", &mut unknown);
        if !unknown.is_empty() {
            errors.push(format!("Unknown fields: {}. Use only the fields get_config returns.", unknown.join(", ")));
        }
        let mut c: BotConfig = match serde_json::from_value(a["draft"].clone()) {
            Ok(c) => c,
            Err(e) => {
                errors.push(format!("The draft is not a Bot configuration: {e}. Compare with get_config."));
                return Ok((None, instances, errors, warnings));
            }
        };
        c.normalize();
        if let Err(e) = c.validate() {
            errors.push(format!("{e:#}"));
        }
        if !c.id.is_empty() && self.store.bot(&c.id).is_err() {
            errors.push(format!("No Bot has id {}; leave id empty for a new Bot", c.id));
        }
        let hosts = self.host_entries().await.unwrap_or_default();
        let host_ids: Vec<&str> = hosts.iter().filter_map(|h| h["config"]["id"].as_str()).collect();
        for h in std::iter::once(&c.bot.host).chain(c.workspaces.iter().map(|w| &w.host)) {
            if !h.is_empty() && !host_ids.contains(&h.as_str()) {
                errors.push(format!("Unknown host {h} (list_hosts)"));
            }
        }
        // Each instance id names an existing instance or a new one, with the capability its use needs
        let existing = self.store.instances()?;
        let plugin_of = |id: &str| -> Option<String> {
            if id == APP_INSTANCE {
                return Some(builtin::APP_NOTIFY.into());
            }
            new_refs.get(id).cloned().or_else(|| existing.iter().find(|i| i.id == id).map(|i| i.connector_id.clone()))
        };
        let mut need = |id: &str, cap: &str, what: &str| match plugin_of(id) {
            None => errors.push(format!("{what}: no instance {id} (list_instances, or a \"new:\" ref in instances)")),
            Some(pid) if !manifests.iter().any(|m| m.id == pid && m.has(cap)) => errors.push(format!("{what}: {id} ({pid}) cannot {cap}")),
            _ => {}
        };
        for id in &c.triggers {
            need(id, "trigger", "triggers");
        }
        for id in &c.notify {
            need(id, "notify", "notify");
        }
        for al in &c.allow {
            need(&al.instance, "trigger", "allow");
        }
        if c.task.computer_use {
            let support_of = |hid: &str| {
                hosts.iter().find(|h| h["config"]["id"].as_str() == Some(hid)).and_then(|h| {
                    host_supports_computer_use(h["status"]["hello"]["os"].as_str(), h["status"]["hello"]["arch"].as_str())
                })
            };
            let target_hosts: Vec<&str> = if c.workspaces.is_empty() {
                vec![c.bot.host.as_str()]
            } else {
                c.workspaces.iter().map(|w| w.host.as_str()).collect()
            };
            let known: Vec<(&str, bool)> = target_hosts.into_iter().filter_map(|h| support_of(h).map(|ok| (h, ok))).collect();
            if !known.is_empty() && known.iter().all(|(_, ok)| !*ok) {
                errors.push("None of the target hosts support computer use (Windows x86_64 or macOS only).".into());
            } else if known.iter().any(|(_, ok)| !*ok) {
                let unsupported: Vec<&str> = known.iter().filter(|(_, ok)| !*ok).map(|(h, _)| *h).collect();
                warnings.push(format!("Host(s) {} do not support computer use; only spawn computer_use tasks on Windows x64 or macOS.", unsupported.join(", ")));
            }
        }
        if c.accept == Accept::Auto {
            warnings.push("accept is auto: tasks start without review; new Bots usually start in observe".into());
        }
        Ok((Some(c), instances, errors, warnings))
    }

    /// Read a connector package from a host: a .yiconnector file, or a folder with connector.json, the component and extras
    pub(super) async fn package_from_host(&self, host: &str, path: &str) -> Result<package::Staged> {
        use base64::Engine as _;
        let read = |p: String| async move {
            let r = self.rpc(host, "fs.read", json!({"path": p, "raw": true})).await?;
            base64::engine::general_purpose::STANDARD.decode(r["base64"].as_str().unwrap_or("")).map_err(|e| anyhow!("{e}"))
        };
        let is_dir = self.rpc(host, "fs.list", json!({"path": path})).await.is_ok();
        let wasm = self.wasm.clone().ok_or_else(|| {
            AppError::coded(
                error_codes::UNSUPPORTED,
                "connector.runtimeNotStarted",
                "Connector runtime is not running",
            )
        })?;
        if !is_dir {
            let zip = read(path.to_string()).await?;
            return blocking(move || -> Result<package::Staged> {
                let s = package::from_zip(&zip)?;
                wasm.check(s.main()?)?;
                Ok(s)
            })
            .await?;
        }
        let join = |f: &str| format!("{}/{f}", path.trim_end_matches(['/', '\\']));
        let manifest = read(join("connector.json")).await?;
        let main = serde_json::from_slice::<Value>(&manifest).ok().and_then(|m| m["main"].as_str().map(str::to_string)).unwrap_or_else(|| "connector.wasm".into());
        let mut files = vec![("connector.json".to_string(), manifest)];
        files.push((
            main.clone(),
            read(join(&main)).await.map_err(|e| {
                AppError::coded(
                    error_codes::INTERNAL,
                    "connector.readFileFailed",
                    format!("Failed to read {main}: {e:#}"),
                )
                .param("path", main.as_str())
                .param_cause("cause", yi_client::error_detail(&e), format!("{e:#}"))
            })?,
        ));
        for extra in ["prompt.md", "README.md", "LICENSE"] {
            if let Ok(b) = read(join(extra)).await {
                files.push((extra.to_string(), b));
            }
        }
        blocking(move || -> Result<package::Staged> {
            let s = package::finish(files)?;
            wasm.check(s.main()?)?;
            Ok(s)
        })
        .await?
    }

    /// Read-only lookups a Bot uses to change its configuration
    pub(super) async fn setup_tool(&self, tool: &str, a: &Value) -> Result<Value> {
        let s = |k: &str| a[k].as_str().map(str::to_string).ok_or_else(|| anyhow!("Missing argument {k}"));
        match tool {
            "list_hosts" => Ok(json!(self
                .host_entries()
                .await?
                .iter()
                .map(|h| {
                    let os = h["status"]["hello"]["os"].as_str();
                    let arch = h["status"]["hello"]["arch"].as_str();
                    json!({
                        "id": h["config"]["id"],
                        "name": h["config"]["name"],
                        "connected": h["status"]["status"] == "connected",
                        "home": h["status"]["hello"]["home"],
                        "os": h["status"]["hello"]["os"],
                        "arch": h["status"]["hello"]["arch"],
                        "computerUse": host_supports_computer_use(os, arch),
                    })
                })
                .collect::<Vec<_>>())),
            "list_tools" => {
                let id = s("host")?;
                let hosts = self.host_entries().await?;
                let h = hosts.iter().find(|h| h["config"]["id"] == id.as_str()).ok_or_else(|| anyhow!("No host {id}"))?;
                if h["status"]["status"] != "connected" {
                    bail!("Host {id} is not connected");
                }
                Ok(json!(h["status"]["hello"]["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|t| AI_TOOLS.contains(&t["kind"].as_str().unwrap_or("")))
                    .map(|t| json!({"tool": t["kind"], "available": t["available"], "version": t["version"]}))
                    .collect::<Vec<_>>()))
            }
            "list_models" => self.rpc(&s("host")?, "tools.models", json!({"tool": s("tool")?})).await,
            "list_connectors" => {
                let off = self.disabled_plugins();
                Ok(json!(self
                    .manifests()
                    .into_iter()
                    .map(|m| json!({
                        "id": m.id,
                        "name": m.name.en,
                        "description": m.description.en,
                        "runtime": m.runtime,
                        "capabilities": m.capabilities,
                        "permissions": m.permissions,
                        "config": m.config,
                        "singleton": m.singleton,
                        "disabled": off.contains(&m.id),
                    }))
                    .collect::<Vec<_>>()))
            }
            "list_instances" => self.instances_view(),
            _ => bail!("Unknown tool: {tool}"),
        }
    }

    /// Secret cards for a Bot: the instances it uses that miss a required secret, and the ones it asked for with
    /// request_secret. Each lists its secret fields with labels from the connector's schema
    pub(super) fn secret_cards(&self, c: &BotConfig) -> Vec<Value> {
        let requests = self.bots.lock().unwrap().get(&c.id).map(|r| r.secret_requests.clone()).unwrap_or_default();
        let used = bot_instances(c);
        let mut out = vec![];
        for inst in self.store.instances().unwrap_or_default() {
            if !used.contains(&inst.id) {
                continue;
            }
            let Some(m) = self.manifest(&inst.connector_id) else { continue };
            let empty = |k: &str| inst.config.get(k).map_or(true, |v| v.is_null() || v.as_str() == Some(""));
            let required: Vec<&str> = m.config["required"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).collect();
            let req = requests.iter().find(|r| r.instance_id == inst.id);
            let keys: Vec<String> = secret_keys(&m.config)
                .into_iter()
                .filter(|k| req.is_some_and(|r| r.fields.contains(k)) || (required.contains(&k.as_str()) && empty(k)))
                .collect();
            if keys.is_empty() {
                continue;
            }
            let fields: Vec<Value> = keys
                .iter()
                .map(|k| {
                    let p = &m.config["properties"][k];
                    json!({
                        "key": k, "title": p["title"], "titleEn": p["x-en"]["title"], "description": p["description"],
                        "descriptionEn": p["x-en"]["description"], "missing": empty(k),
                    })
                })
                .collect();
            out.push(json!({
                "instanceId": inst.id, "name": inst.name, "connectorId": inst.connector_id, "enabled": inst.enabled,
                "requestId": req.map(|r| r.id.clone()), "reason": req.map(|r| r.reason.clone()), "fields": fields,
            }));
        }
        out
    }

    /// Instances a Bot stopped using that never became usable (disabled and still missing a required setting, such as
    /// one it created and then replaced with a better one) and no other Bot uses: nobody would ever fill them in
    async fn drop_unfinished(&self, before: &[String]) {
        let used: HashSet<String> = self.store.bots().unwrap_or_default().iter().flat_map(|b| bot_instances(&b.config)).collect();
        for inst in self.store.instances().unwrap_or_default() {
            if !before.contains(&inst.id) || used.contains(&inst.id) || inst.enabled {
                continue;
            }
            let Some(m) = self.manifest(&inst.connector_id) else { continue };
            if connectors::validate_config(&m.config, &inst.config, true).is_ok() {
                continue;
            }
            self.stop_instance(&inst.id);
            let _ = self.store.delete_instance(&inst.id);
            let _ = self.prune_instance(&inst.id);
        }
    }

    /// Save a checked configuration: its new connector instances first (one still missing a secret is created disabled,
    /// for the owner to fill in), then the Bot with the "new:" refs swapped for their ids. Returns the saved
    /// configuration and the instances waiting for secrets
    pub(super) async fn apply_config(&self, mut c: BotConfig, instances: &[Value], origin: &str) -> Result<(BotConfig, Vec<Value>)> {
        let mut ids: HashMap<String, String> = HashMap::new();
        let mut pending = vec![];
        for i in instances {
            let pid = i["connectorId"].as_str().unwrap_or("").to_string();
            let m = self.manifest(&pid).ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "connector.notFound",
                    format!("Connector not found: {pid}"),
                )
                .param("id", pid.as_str())
            })?;
            let config = i["config"].clone();
            let missing: Vec<String> = m.config["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .filter(|k| config.get(*k).map_or(true, |v| v.is_null() || v.as_str() == Some("")))
                .map(str::to_string)
                .collect();
            let name = i["name"].as_str().unwrap_or("").to_string();
            let inst = Instance { id: String::new(), connector_id: pid, name, config, enabled: missing.is_empty() };
            let id = self.save_instance(inst).await?;
            if !missing.is_empty() {
                let name = self.store.instances()?.into_iter().find(|x| x.id == id).map(|x| x.name).unwrap_or_default();
                pending.push(json!({"id": id, "name": name, "missing": missing}));
            }
            ids.insert(i["ref"].as_str().unwrap_or("").to_string(), id);
        }
        let map = |x: &mut String| {
            if let Some(id) = ids.get(x.as_str()) {
                *x = id.clone();
            }
        };
        c.triggers.iter_mut().for_each(map);
        c.notify.iter_mut().for_each(map);
        c.allow.iter_mut().for_each(|a| map(&mut a.instance));
        let before = self.store.bot(&c.id).map(|b| bot_instances(&b.config)).unwrap_or_default();
        let saved = self.save(c, origin).await?;
        self.drop_unfinished(&before).await;
        self.changed();
        if !pending.is_empty() {
            if let Ok(h) = self.hub() {
                h.emit_event(json!({"type": "bots.secretsNeeded", "botId": saved.id, "name": saved.name, "pending": pending}));
            }
        }
        Ok((saved, pending))
    }
}
