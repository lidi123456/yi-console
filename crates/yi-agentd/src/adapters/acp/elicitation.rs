use serde_json::{json, Value};
use std::collections::HashSet;
use yi_proto::*;

#[derive(Debug, Clone)]
pub(super) struct PendingElicit {
    pub(super) rpc_id: Value,
    pub(super) fields: Vec<ElicitField>,
}

#[derive(Debug, Clone)]
pub(super) enum ElicitField {
    /// Antigravity's `ask_question` form (`qN` for options, `qN_other` for free-text)
    AskQuestion {
        question_id: String,
        select_key: Option<String>,
        other_key: Option<String>,
        multi: bool,
    },
    /// Generic ACP/MCP `elicitation/create` form property
    Property {
        question_id: String,
        key: String,
        kind: ElicitPropKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ElicitPropKind {
    String,
    MultiArray,
    Bool,
    Integer,
    Number,
}


pub(super) fn elicit_title(tool: ToolKind, custom_name: Option<&str>, msg: Option<&str>) -> (String, Option<ErrorDetail>) {
    let m = msg.map(str::trim).unwrap_or("");
    let generic = m.is_empty()
        || m == "The agent has a question."
        || (m.starts_with("The agent has ") && m.ends_with(" questions."));
    if generic {
        let name = match tool {
            ToolKind::Antigravity => "Antigravity",
            ToolKind::Cursor => "Cursor",
            ToolKind::Kiro => "Kiro",
            ToolKind::Qoder => "Qoder",
            ToolKind::Codebuddy => "CodeBuddy",
            ToolKind::Opencode => "OpenCode",
            ToolKind::Acp => custom_name.filter(|s| !s.is_empty()).unwrap_or("ACP"),
            _ => tool.as_str(),
        };
        (
            format!("{name} has a question for you"),
            Some(ErrorDetail::new("question.promptTitle").param("name", name)),
        )
    } else {
        (m.to_string(), None)
    }
}

pub(super) fn elicit_options(prop: &Value) -> Vec<QuestionOption> {
    let src = if prop["type"] == "array" { &prop["items"] } else { prop };
    if let Some(arr) = src["oneOf"].as_array().or_else(|| src["anyOf"].as_array()) {
        return arr
            .iter()
            .filter_map(|o| {
                let id = match &o["const"] {
                    Value::String(s) if !s.is_empty() => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => return None,
                };
                let label = o["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(&id).to_string();
                let description = o["description"].as_str().unwrap_or("").to_string();
                Some(QuestionOption { id, label, description, label_key: None })
            })
            .collect();
    }
    if let Some(arr) = src["enum"].as_array() {
        let names = src["enumNames"].as_array();
        return arr
            .iter()
            .enumerate()
            .filter_map(|(i, val)| {
                let id = match val {
                    Value::String(s) if !s.is_empty() => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => return None,
                };
                let label = names
                    .and_then(|n| n.get(i))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&id)
                    .to_string();
                Some(QuestionOption { id, label, description: String::new(), label_key: None })
            })
            .collect();
    }
    vec![]
}

/// Parse ACP `elicitation/create` (`mode: "form"`). Antigravity builds `q1`/`q1_other`, `q2`/`q2_other`, … for
/// `ask_question`; remaining JSON Schema properties are handled as generic form questions.
pub(super) fn parse_elicitation(params: &Value, fallback_input: Option<&Value>) -> Option<(Vec<Question>, Vec<ElicitField>)> {
    if params["mode"].as_str().is_some_and(|m| m != "form") {
        return None;
    }
    let mut questions = vec![];
    let mut fields = vec![];
    if let Some(props) = params["requestedSchema"]["properties"].as_object() {
        let mut consumed = HashSet::new();
        // Read q1, q2, …, qN numerically so serde_json's BTreeMap key order ("q10" before "q2") preserves question order
        for k in 1usize.. {
            let sk = format!("q{k}");
            let ok = format!("q{k}_other");
            let sel = props.get(&sk);
            let oth = props.get(&ok);
            if sel.is_none() && oth.is_none() {
                break;
            }
            if let Some(s) = sel {
                consumed.insert(sk.clone());
                let has_other = oth.is_some_and(|o| o["type"].as_str().unwrap_or("string") == "string");
                if has_other {
                    consumed.insert(ok.clone());
                }
                let multi = s["type"] == "array";
                let options = elicit_options(s);
                let question = s["title"]
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .or_else(|| s["description"].as_str().filter(|t| !t.is_empty()))
                    .unwrap_or(&sk)
                    .to_string();
                let secret = s["format"] == "password" || s["writeOnly"] == json!(true);
                let (select_key, other_key, allow_other) = if options.is_empty() && !has_other {
                    (None, Some(sk.clone()), true)
                } else {
                    (Some(sk.clone()), has_other.then(|| ok.clone()), has_other)
                };
                questions.push(Question {
                    id: sk.clone(),
                    header: String::new(),
                    question,
                    options,
                    multi_select: multi,
                    allow_other,
                    secret,
                });
                fields.push(ElicitField::AskQuestion { question_id: sk, select_key, other_key, multi });
            } else if let Some(o) = oth {
                consumed.insert(ok.clone());
                let question = o["title"]
                    .as_str()
                    .filter(|t| !t.is_empty() && *t != "Other")
                    .or_else(|| {
                        o["description"]
                            .as_str()
                            .and_then(|d| d.strip_prefix("Optional free-form answer to: "))
                            .filter(|t| !t.is_empty())
                    })
                    .or_else(|| o["description"].as_str().filter(|t| !t.is_empty()))
                    .unwrap_or(&ok)
                    .to_string();
                let secret = o["format"] == "password" || o["writeOnly"] == json!(true);
                questions.push(Question {
                    id: sk.clone(),
                    header: String::new(),
                    question,
                    options: vec![],
                    multi_select: false,
                    allow_other: true,
                    secret,
                });
                fields.push(ElicitField::AskQuestion { question_id: sk, select_key: None, other_key: Some(ok), multi: false });
            }
        }
        for (key, prop) in props {
            if consumed.contains(key) {
                continue;
            }
            let ptype = prop["type"].as_str().unwrap_or("string");
            let title = prop["title"].as_str().map(str::trim).unwrap_or("");
            let desc = prop["description"].as_str().map(str::trim).unwrap_or("");
            let (header, question) = if !title.is_empty() && !desc.is_empty() && title != desc && title.chars().count() <= 32 {
                (title.to_string(), desc.to_string())
            } else {
                (
                    String::new(),
                    if !title.is_empty() {
                        title
                    } else if !desc.is_empty() {
                        desc
                    } else {
                        key.as_str()
                    }
                    .to_string(),
                )
            };
            let secret = prop["format"] == "password" || prop["writeOnly"] == json!(true);
            let opts = elicit_options(prop);
            let (options, multi_select, allow_other, kind) = if ptype == "boolean" {
                (
                    vec![
                        QuestionOption { id: "true".into(), label: "Yes".into(), description: String::new(), label_key: Some("common.yes".into()) },
                        QuestionOption { id: "false".into(), label: "No".into(), description: String::new(), label_key: Some("common.no".into()) },
                    ],
                    false,
                    false,
                    ElicitPropKind::Bool,
                )
            } else if !opts.is_empty() {
                let multi = ptype == "array";
                (opts, multi, false, if multi { ElicitPropKind::MultiArray } else { ElicitPropKind::String })
            } else {
                let kind = match ptype {
                    "integer" => ElicitPropKind::Integer,
                    "number" => ElicitPropKind::Number,
                    _ => ElicitPropKind::String,
                };
                (vec![], false, true, kind)
            };
            questions.push(Question {
                id: key.clone(),
                header,
                question,
                options,
                multi_select,
                allow_other,
                secret,
            });
            fields.push(ElicitField::Property { question_id: key.clone(), key: key.clone(), kind });
        }
    }
    if questions.is_empty() {
        if let Some(arr) = fallback_input.and_then(|v| v["questions"].as_array()) {
            for (idx, q) in arr.iter().enumerate() {
                let k = idx + 1;
                let sk = format!("q{k}");
                let ok = format!("q{k}_other");
                let question = q["question"].as_str().unwrap_or("").trim().to_string();
                if question.is_empty() {
                    continue;
                }
                let multi = q["is_multi_select"].as_bool().or_else(|| q["multiSelect"].as_bool()).unwrap_or(false);
                let options: Vec<QuestionOption> = q["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .filter_map(|(oi, o)| {
                        if let Some(s) = o.as_str().filter(|s| !s.is_empty()) {
                            Some(QuestionOption { id: (oi + 1).to_string(), label: s.to_string(), description: String::new(), label_key: None })
                        } else {
                            let label = o["label"].as_str().or_else(|| o["text"].as_str())?.to_string();
                            let id = o["id"].as_str().map(str::to_string).unwrap_or_else(|| (oi + 1).to_string());
                            let description = o["description"].as_str().unwrap_or("").to_string();
                            Some(QuestionOption { id, label, description, label_key: None })
                        }
                    })
                    .collect();
                let select_key = (!options.is_empty()).then(|| sk.clone());
                questions.push(Question {
                    id: sk.clone(),
                    header: q["header"].as_str().unwrap_or("").to_string(),
                    question,
                    options,
                    multi_select: multi,
                    allow_other: true,
                    secret: false,
                });
                fields.push(ElicitField::AskQuestion { question_id: sk, select_key, other_key: Some(ok), multi });
            }
        }
    }
    (!questions.is_empty()).then_some((questions, fields))
}

pub(super) fn elicit_response(el: &PendingElicit, option_id: &str, answers: &[QuestionAnswer]) -> Value {
    let result = match option_id {
        QUESTION_ANSWER => {
            let mut content = serde_json::Map::new();
            for field in &el.fields {
                match field {
                    ElicitField::AskQuestion { question_id, select_key, other_key, multi } => {
                        let Some(ans) = answers.iter().find(|a| a.question_id == *question_id) else { continue };
                        if let Some(sk) = select_key {
                            if !ans.selected.is_empty() {
                                let v = if *multi { json!(ans.selected) } else { json!(ans.selected[0]) };
                                content.insert(sk.clone(), v);
                            }
                        }
                        let text = ans.text.trim();
                        if !text.is_empty() {
                            if let Some(ok) = other_key.as_ref().or(select_key.as_ref()) {
                                content.insert(ok.clone(), json!(text));
                            }
                        }
                    }
                    ElicitField::Property { question_id, key, kind } => {
                        let Some(ans) = answers.iter().find(|a| a.question_id == *question_id) else { continue };
                        match kind {
                            ElicitPropKind::MultiArray => {
                                if !ans.selected.is_empty() {
                                    content.insert(key.clone(), json!(ans.selected));
                                }
                            }
                            ElicitPropKind::Bool => {
                                let raw = ans.selected.first().map(String::as_str).unwrap_or_else(|| ans.text.trim());
                                if let Ok(b) = raw.parse::<bool>() {
                                    content.insert(key.clone(), json!(b));
                                }
                            }
                            ElicitPropKind::Integer => {
                                let raw = ans.selected.first().map(String::as_str).unwrap_or_else(|| ans.text.trim());
                                if let Ok(n) = raw.parse::<i64>() {
                                    content.insert(key.clone(), json!(n));
                                } else if !raw.is_empty() {
                                    content.insert(key.clone(), json!(raw));
                                }
                            }
                            ElicitPropKind::Number => {
                                let raw = ans.selected.first().map(String::as_str).unwrap_or_else(|| ans.text.trim());
                                if let Ok(n) = raw.parse::<f64>() {
                                    content.insert(key.clone(), json!(n));
                                } else if !raw.is_empty() {
                                    content.insert(key.clone(), json!(raw));
                                }
                            }
                            ElicitPropKind::String => {
                                let raw = ans
                                    .selected
                                    .first()
                                    .map(String::as_str)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| ans.text.trim());
                                if !raw.is_empty() {
                                    content.insert(key.clone(), json!(raw));
                                }
                            }
                        }
                    }
                }
            }
            json!({"action":"accept","content":content})
        }
        "cancelled" => json!({"action":"cancel"}),
        _ => json!({"action":"decline"}),
    };
    json!({"jsonrpc":"2.0","id":el.rpc_id,"result":result})
}
