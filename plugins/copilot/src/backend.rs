//! The three backends behind one ghost text: how the request around the caret
//! is shaped, where it goes, and what counts as a suggestion in the answer.

use openidea_plugin::host::{self, storage};
use openidea_plugin::providers::Document;
use openidea_plugin::text::offset;
use openidea_plugin::{HttpRequest, Position};
use serde_json::{Value, json};

use crate::auth;

/// Context sent around the caret.
const DEFAULT_PREFIX: usize = 3000;
const DEFAULT_SUFFIX: usize = 1000;
const DEFAULT_MIN_CHARS: usize = 2;

/// Characters after which a suggestion is welcome even before `min_chars`.
const TRIGGERS: &str = "=(:,{[;.>-+*/&|!?";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    Copilot,
    OpenAi,
    Ollama,
}

impl Backend {
    pub fn parse(key: &str) -> Option<Backend> {
        match key {
            "copilot" => Some(Backend::Copilot),
            "openai" => Some(Backend::OpenAi),
            "ollama" => Some(Backend::Ollama),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Backend::Copilot => "copilot",
            Backend::OpenAi => "openai",
            Backend::Ollama => "ollama",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Backend::Copilot => "GitHub Copilot",
            Backend::OpenAi => "OpenAI-compatible",
            Backend::Ollama => "Ollama (local)",
        }
    }
}

/// How the context is sent: a chat model asked to continue, or a plain
/// fill-in-the-middle prompt with a suffix.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Chat,
    Completions,
}

/// What a request and its answer look like.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Chat,
    Completions,
}

pub struct Config {
    pub backend: Backend,
    /// Base URL without a trailing slash; empty for Copilot, which uses the
    /// endpoint GitHub hands out at sign-in.
    pub endpoint: String,
    /// Empty means "the backend's default model".
    pub model: String,
    pub style: Style,
    pub enabled: bool,
    pub min_chars: usize,
    pub prefix_chars: usize,
    pub suffix_chars: usize,
    pub disabled: Vec<String>,
}

/// A value the user can change in two places: a command writes it to storage,
/// the Settings page holds the schema default. Storage wins, so a command is
/// never silently overridden by a stale setting.
fn pref(storage_key: &str, setting_key: &str, default: &str) -> String {
    if let Some(v) = storage::get(storage_key).ok().flatten() {
        if !v.is_empty() {
            return v;
        }
    }
    host::setting_string(setting_key).filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned())
}

pub fn enabled() -> bool {
    match storage::get("enabled").ok().flatten() {
        Some(v) => v != "false",
        None => host::setting_bool("enabled").unwrap_or(true),
    }
}

fn number(setting: &str, default: usize) -> usize {
    host::setting_number(setting).map(|n| n.max(0.0) as usize).unwrap_or(default)
}

pub fn config() -> Config {
    let backend = Backend::parse(&pref("backend", "backend", "copilot")).unwrap_or(Backend::Copilot);
    let style = match host::setting_string("requestStyle").as_deref() {
        Some("chat") => Style::Chat,
        Some("completions") => Style::Completions,
        // Auto: fill-in-the-middle for local code models, chat for the rest.
        _ => match backend {
            Backend::Ollama => Style::Completions,
            _ => Style::Chat,
        },
    };
    let (endpoint, default_model) = match backend {
        // Copilot's endpoint and model come from the signed-in account.
        Backend::Copilot => (String::new(), ""),
        Backend::OpenAi => (
            pref("endpoint", "endpoint", "https://api.openai.com/v1"),
            match style {
                Style::Chat => "gpt-4o-mini",
                Style::Completions => "gpt-3.5-turbo-instruct",
            },
        ),
        Backend::Ollama => (pref("endpoint", "endpoint", "http://localhost:11434"), "qwen2.5-coder:1.5b"),
    };
    let model = pref("model", "model", default_model);
    let disabled = host::setting_string("disabledLanguages")
        .unwrap_or_default()
        .split(',')
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    Config {
        backend,
        endpoint,
        model,
        style,
        enabled: enabled(),
        min_chars: number("minChars", DEFAULT_MIN_CHARS),
        prefix_chars: number("prefixChars", DEFAULT_PREFIX),
        suffix_chars: number("suffixChars", DEFAULT_SUFFIX),
        disabled,
    }
}

fn tail(s: &str, max: usize) -> &str {
    match s.char_indices().rev().nth(max.saturating_sub(1)) {
        Some((i, _)) if s.chars().count() > max => &s[i..],
        _ => s,
    }
}

fn head(s: &str, max: usize) -> &str {
    s.char_indices().nth(max).map_or(s, |(i, _)| &s[..i])
}

/// The text before and after the caret, or `None` when a suggestion would be
/// noise: mid-word, too little typed yet, or nothing on either side.
pub fn context<'a>(cfg: &Config, doc: &'a Document, at: Position) -> Option<(&'a str, &'a str)> {
    if cfg.disabled.iter().any(|l| l == &doc.language) {
        return None;
    }
    let at = offset(&doc.text, at)?;
    let (before, after) = doc.text.split_at(at);
    // Only at the end of a line, or before closing punctuation.
    let rest_of_line = after.split('\n').next().unwrap_or("");
    if !rest_of_line.trim().chars().all(|c| ")]}>;,'\"`".contains(c)) {
        return None;
    }
    // Enough of a word to complete, or the character right after a trigger
    // (`=`, `(`, `,`, `{`, `.` …), which is where a suggestion is wanted most.
    let trimmed = before.trim_end();
    let word = trimmed.rsplit(|c: char| c.is_whitespace()).next().unwrap_or("");
    let typed = word.chars().count();
    let trigger = trimmed.chars().last().is_some_and(|c| TRIGGERS.contains(c));
    if typed < cfg.min_chars && !(trigger && typed >= 1) {
        return None;
    }
    let prefix = tail(before, cfg.prefix_chars);
    let suffix = head(after, cfg.suffix_chars);
    if prefix.trim().is_empty() && suffix.trim().is_empty() {
        return None;
    }
    Some((prefix, suffix))
}

/// The system prompt for the chat style. It is the only thing standing between
/// the user and a model that answers with prose.
const SYSTEM: &str = "You are a code completion engine inside an editor. Continue the code at the <cursor/> marker, matching the indentation, naming and style of the code around it. Reply with only the text to insert at the marker: no explanation, no markdown fences, no commentary, never wrap the reply in XML or HTML tags (no <final_answer>, no <answer>, no <response>), and never repeat the prefix or the suffix.";

fn chat_body(model: &str, prefix: &str, suffix: &str) -> String {
    json!({
        "model": model,
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": format!("<prefix>\n{prefix}\n</prefix>\n<cursor/>\n<suffix>\n{suffix}\n</suffix>")},
        ],
        "temperature": 0,
        "max_tokens": 160,
        "stream": false,
    })
    .to_string()
}

fn completions_body(model: &str, prefix: &str, suffix: &str) -> String {
    json!({
        "model": model,
        "prompt": prefix,
        "suffix": suffix,
        "max_tokens": 96,
        "temperature": 0,
        "stream": false,
        "stop": ["\n\n"],
    })
    .to_string()
}

fn path(base: &str, style: Style, backend: Backend) -> String {
    let base = base.trim_end_matches('/');
    match (style, backend) {
        (Style::Chat, Backend::Ollama) => format!("{base}/v1/chat/completions"),
        (Style::Chat, _) => format!("{base}/chat/completions"),
        (Style::Completions, Backend::Ollama) => format!("{base}/v1/completions"),
        (Style::Completions, _) => format!("{base}/completions"),
    }
}

/// The request for one suggestion, with the credentials the IDE injects.
pub fn request(cfg: &Config, endpoint: &str, model: &str, prefix: &str, suffix: &str) -> (HttpRequest, Kind) {
    let style = match cfg.backend {
        Backend::Copilot => Style::Chat,
        _ => cfg.style,
    };
    let kind = match style {
        Style::Chat => Kind::Chat,
        Style::Completions => Kind::Completions,
    };
    let body = match style {
        Style::Chat => chat_body(model, prefix, suffix),
        Style::Completions => completions_body(model, prefix, suffix),
    };
    let mut req = HttpRequest::post(&path(endpoint, style, cfg.backend), body);
    req.headers.push(("Content-Type".into(), "application/json".into()));
    req.timeout_ms = Some(15_000);
    match cfg.backend {
        Backend::Copilot => {
            req.headers.push(("Authorization".into(), format!("Bearer {{{{secret:{}}}}}", auth::SESSION_TOKEN)));
            req.headers.push(("Copilot-Integration-Id".into(), "vscode-chat".into()));
            req.headers.push(("Openai-Intent".into(), "conversation-panel".into()));
            req.headers.push(("Editor-Version".into(), auth::EDITOR.into()));
            req.headers.push(("Editor-Plugin-Version".into(), auth::EDITOR.into()));
        }
        Backend::OpenAi => {
            req.headers.push(("Authorization".into(), "Bearer {{secret:api-key}}".into()));
        }
        Backend::Ollama => {}
    }
    (req, kind)
}

/// How far down the list an id belongs, whatever its metadata says. Search,
/// research and agentic models are here to answer questions, not to continue
/// code: they wrap what they produce in markers such as `<final_answer>`.
fn penalty(id: &str) -> u8 {
    let id = id.to_ascii_lowercase();
    if id.starts_with("copilot-")
        || id.contains("search")
        || id.contains("research")
        || id.contains("agent")
        || id.contains("embed")
    {
        return 8;
    }
    const FAMILIES: [&str; 14] = [
        "gpt", "claude", "gemini", "codex", "sonnet", "opus", "haiku", "deepseek", "qwen", "kimi", "glm", "llama",
        "mistral", "phi",
    ];
    if FAMILIES.iter().any(|family| id.contains(family)) {
        return 0;
    }
    // An id this plugin does not recognise: after the families known to code.
    2
}

/// The models the endpoint will really answer a chat request for, best first.
/// The inventory's first entry is not necessarily one of them: it can be an
/// embedding or an internal record, and asking for it is answered with
/// HTTP 400 `model_not_supported`.
pub fn parse_models(text: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return Vec::new() };
    let Some(data) = v["data"].as_array() else { return Vec::new() };
    let mut ranked: Vec<(u8, &str)> = Vec::new();
    for model in data {
        let Some(id) = model["id"].as_str() else { continue };
        let mut score = 0u8;
        match model["supported_endpoints"].as_array() {
            Some(routes) if routes.iter().any(|r| r.as_str() == Some("/chat/completions")) => score += 4,
            // Named, and chat is not one of them: this plugin cannot speak to it.
            Some(_) => continue,
            // Not stated either way: worth a try, after the ones that say yes.
            None => score += 1,
        }
        match model["capabilities"]["type"].as_str() {
            Some(kind) if kind != "chat" => continue,
            Some(_) => score += 2,
            None => {}
        }
        match model["policy"]["state"].as_str() {
            Some(state) if state != "enabled" => continue,
            Some(_) => score += 1,
            None => {}
        }
        if model["model_picker_enabled"].as_bool().unwrap_or(false) {
            score += 2;
        }
        if model["capabilities"]["supports"]["reasoning"].as_bool().unwrap_or(false) {
            // Thinking tokens are latency the caret does not wait for.
            score = score.saturating_sub(1);
        }
        ranked.push((score.saturating_sub(penalty(id)), id));
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    ranked.into_iter().map(|(_, id)| id.to_owned()).collect()
}

/// Wrappers a model may put around what it produces. They are stripped
/// wherever they appear: a tag in the middle of the code is still a tag.
const WRAPPERS: &[&str] = &[
    "<final_answer>",
    "</final_answer>",
    "<answer>",
    "</answer>",
    "<response>",
    "</response>",
    "<completion>",
    "</completion>",
    "<output>",
    "</output>",
    "<result>",
    "</result>",
];

/// The text a model should insert: fences and the wrappers it likes to hide
/// behind are dropped, the indentation of the code itself is kept.
fn clean(raw: &str) -> String {
    let mut text = raw.to_owned();
    for wrapper in WRAPPERS {
        text = text.replace(wrapper, "");
    }
    let body = if text.trim_start().starts_with("```") {
        let trimmed = text.trim();
        let inner = trimmed.lines().skip(1).collect::<Vec<_>>().join("\n");
        let inner = inner.trim_end();
        inner.strip_suffix("```").unwrap_or(inner).trim_end().to_owned()
    } else {
        text.trim_end().to_owned()
    };
    body.trim_start_matches('\n').to_owned()
}

/// The suggestion in an answer, or the reason there is none.
pub fn extract(kind: Kind, text: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(text).map_err(|_| "sent a response this plugin cannot read".to_owned())?;
    if let Some(message) = v["error"]["message"].as_str() {
        return Err(message.to_owned());
    }
    let raw = match kind {
        Kind::Chat => v["choices"][0]["message"]["content"].as_str(),
        Kind::Completions => v["choices"][0]["text"].as_str(),
    }
    .ok_or_else(|| "sent no suggestion".to_owned())?;
    let text = clean(raw);
    if text.trim().is_empty() { Err("sent an empty suggestion".into()) } else { Ok(text) }
}
