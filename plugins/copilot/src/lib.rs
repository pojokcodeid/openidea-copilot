//! `pojokcodeid.copilot` — GitHub Copilot-style ghost text for OpenIDEA.
//!
//! One inline-completion provider, three backends: GitHub Copilot behind a
//! device-code sign-in, any OpenAI-compatible endpoint, and a local Ollama
//! server. The IDE cancels a request as soon as the user types on (the fetch
//! returns `Cancelled`), and the tokens are filled in by the IDE
//! (`{{secret:name}}`) so they never live in this code.

mod auth;
mod backend;

use backend::{Backend, Config};
use openidea_plugin::host::{self, storage};
use openidea_plugin::providers::{Document, InlineSuggestion, Providers};
use openidea_plugin::{
    Error, Event, HttpRequest, Invocation, LogLevel, NotificationLevel, PickItem, Plugin, Position, StatusItem,
    register_plugin,
};

/// Used when the account's model list cannot be read, so a sign-in still ends
/// in ghost text instead of in an error about a list the user never asked for.
const DEFAULT_COPILOT_MODEL: &str = "gpt-4o";

/// The ranking of the inventory that chose the remembered model. Bumped when
/// the ranking changes, so a model remembered under an older one — such as a
/// search model picked before they were ranked apart — is chosen again.
const MODEL_RANK: &str = "2";

#[derive(Default)]
pub struct CopilotPlugin {
    /// Why the last request failed, so it is logged once rather than per keystroke.
    last_error: Option<String>,
    /// The last failure shown to the user, so a notice is not repeated.
    last_notice: Option<String>,
    /// Where the last attempt stopped, so "no ghost text" is readable instead of guessed at.
    last_trace: Option<String>,
    /// What the status bar shows now, so it is rewritten only when it changes.
    status_text: Option<String>,
}

/// The command's argument, or what the user types (pre-filled with `current`);
/// `None` when dismissed.
fn arg_or_input(arg: Option<&str>, prompt: &str, current: &str) -> Result<Option<String>, Error> {
    let value = match arg {
        Some(a) => Some(a.to_owned()),
        None => host::input(prompt, Some(current))?,
    };
    Ok(value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()))
}

fn head(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Shown once when suggestions are off, because silence reads as "broken".
const OFF_NOTICE: &str = "Suggestions are off. Run “Copilot: Enable / Disable Suggestions” (Command Palette) to turn them on.";

/// What to tell the user about a failed request: why, and what to do.
fn advice(endpoint: &str, failure: &Result<String, Error>) -> String {
    match failure {
        Err(Error::Denied(e)) if e.as_str() == auth::NOT_SIGNED_IN => {
            "GitHub Copilot is not signed in. Run “Copilot: Sign In to GitHub” from the Command Palette.".into()
        }
        Err(Error::Denied(cap)) => format!(
            "Copilot Suggestions may not reach {endpoint} ({cap}). Allow its network access in Settings › Plugins › Copilot Suggestions."
        ),
        Err(Error::Failed(e)) if e.contains("session") => format!(
            "The Copilot session could not be opened: {e}. Run “Copilot: Sign In to GitHub” again."
        ),
        Ok(text) if text.starts_with("HTTP 401") || text.starts_with("HTTP 403") => format!(
            "{endpoint} refused the request ({text}). For GitHub Copilot run “Copilot: Sign In to GitHub” again; otherwise check the API key in Settings › Plugins › Copilot Suggestions."
        ),
        Ok(text) if text.contains("model_not_supported") => format!(
            "{endpoint} does not serve the models it listed ({text}). Run “Copilot: Set Model” and enter a model id your account offers, e.g. gpt-4o."
        ),
        Err(Error::Failed(e)) if e.contains("timed out") => {
            format!("{endpoint} took too long to answer; the model may still be loading, or be too large for this machine.")
        }
        Err(Error::Failed(e)) => format!("Could not reach {endpoint} ({e}). Is it running?"),
        Ok(text) => format!("{endpoint} answered {text}"),
        Err(e) => format!("Could not reach {endpoint}: {e}"),
    }
}

impl CopilotPlugin {
    /// The status bar item, which doubles as the home of a sign-in code and
    /// the one place "suggestions are off" stays visible: a notification
    /// disappears, the status bar does not.
    fn set_status(&mut self, text: &str, tooltip: &str) {
        if self.status_text.as_deref() == Some(text) {
            return;
        }
        host::set_status_item(
            "copilot-status",
            &StatusItem { text: text.into(), tooltip: Some(tooltip.into()), command: Some("status".into()) },
        );
        self.status_text = Some(text.to_owned());
    }

    /// Back to idle: the item reads the state of the suggestions.
    fn rest_status(&mut self) {
        if backend::enabled() {
            self.set_status("Copilot", "Show Copilot Suggestions status");
        } else {
            self.set_status("Copilot off", "Suggestions are off — run Copilot: Enable / Disable Suggestions");
        }
    }

    /// One line in the IDE log for each distinct step of a suggestion, so a
    /// silent "nothing appeared" can be traced to the step that stopped it.
    fn trace(&mut self, step: String) {
        if self.last_trace.as_ref() != Some(&step) {
            host::log(LogLevel::Info, &format!("copilot: {step}"));
            self.last_trace = Some(step);
        }
    }

    /// Where the next suggestion goes, and which model answers it.
    /// Where the next suggestion goes, and which models may answer it (the
    /// first one that works is the one that gets used).
    fn target(&self, cfg: &Config) -> Result<(String, Vec<String>), Error> {
        match cfg.backend {
            Backend::Copilot => {
                auth::ensure_session()?;
                let endpoint = storage::get(auth::K_ENDPOINT)
                    .ok()
                    .flatten()
                    .filter(|e| !e.is_empty())
                    .ok_or_else(|| Error::Failed("GitHub sent no Copilot endpoint".into()))?;
                let models =
                    if cfg.model.is_empty() { self.copilot_models(&endpoint)? } else { vec![cfg.model.clone()] };
                Ok((endpoint, models))
            }
            Backend::OpenAi => {
                if !host::secret_is_set("api-key") {
                    return Err(Error::Denied(
                        "store your API key in Settings › Plugins › Copilot Suggestions".into(),
                    ));
                }
                Ok((cfg.endpoint.clone(), vec![cfg.model.clone()]))
            }
            Backend::Ollama => Ok((cfg.endpoint.clone(), vec![cfg.model.clone()])),
        }
    }

    /// The models worth asking for: the one already known to work, else the
    /// chat models the account's inventory lists, best first. A model list
    /// this plugin cannot read must not cost the user their suggestions: the
    /// reason goes to the log and a known id is used instead.
    fn copilot_models(&self, endpoint: &str) -> Result<Vec<String>, Error> {
        // The remembered model may have been chosen by an older ranking.
        if storage::get(auth::K_RANK).ok().flatten().as_deref() != Some(MODEL_RANK) {
            let _ = storage::delete(auth::K_MODEL);
            let _ = storage::set(auth::K_RANK, MODEL_RANK);
        }
        let refused = self.refused_models();
        if let Some(model) = storage::get(auth::K_MODEL).ok().flatten().filter(|m| !m.is_empty()) {
            if !refused.contains(&model) {
                return Ok(vec![model]);
            }
        }
        let mut req = HttpRequest::get(&format!("{}/models", endpoint.trim_end_matches('/')))
            .header("Authorization", &format!("Bearer {{{{secret:{}}}}}", auth::SESSION_TOKEN))
            .header("Accept", "application/json")
            .header("Editor-Version", auth::EDITOR)
            .header("Editor-Plugin-Version", auth::EDITOR)
            .header("Copilot-Integration-Id", "vscode-chat");
        req.timeout_ms = Some(15_000);
        let listed = match host::fetch(&req) {
            Ok(r) if r.status == 200 => backend::parse_models(&r.text()),
            Ok(r) => {
                host::log(
                    LogLevel::Warn,
                    &format!("copilot: the model list answered HTTP {}: {}", r.status, head(&r.text(), 300)),
                );
                Vec::new()
            }
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(e) => {
                host::log(LogLevel::Warn, &format!("copilot: the model list could not be read: {e}"));
                Vec::new()
            }
        };
        let mut models: Vec<String> = listed.into_iter().filter(|m| !refused.contains(m)).collect();
        if models.is_empty() {
            models.push(DEFAULT_COPILOT_MODEL.to_owned());
        }
        Ok(models)
    }

    /// The models this endpoint has already answered `model_not_supported` for.
    fn refused_models(&self) -> Vec<String> {
        storage::get(auth::K_MODEL_SKIP)
            .ok()
            .flatten()
            .map(|s| s.split(',').filter(|m| !m.is_empty()).map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// Remember that the endpoint will not serve `model`, so the next attempt
    /// starts with a model it might.
    fn refuse_model(&mut self, model: &str) {
        let _ = storage::delete(auth::K_MODEL);
        let mut refused = self.refused_models();
        if !refused.iter().any(|m| m == model) {
            refused.push(model.to_owned());
            let _ = storage::set(auth::K_MODEL_SKIP, &refused.join(","));
        }
    }

    /// One failure: to the log once, to the user once, with what to do next.
    fn complain(&mut self, endpoint: &str, failure: &Result<String, Error>) {
        let message = match failure {
            Ok(m) => m.clone(),
            Err(e) => e.to_string(),
        };
        if self.last_error.as_ref() != Some(&message) {
            host::log(LogLevel::Warn, &format!("copilot: {message}"));
            self.last_error = Some(message);
        }
        // Otherwise a failure only shows in the IDE log, where nobody looks.
        let notice = advice(endpoint, failure);
        if self.last_notice.as_ref() != Some(&notice) {
            host::notify(NotificationLevel::Warning, "Copilot Suggestions", &notice);
            self.last_notice = Some(notice);
        }
    }

    fn sign_in(&mut self) -> Result<String, Error> {
        let device = auth::begin()?;
        storage::set(auth::K_DEVICE, &device.device_code)?;
        storage::set(auth::K_USER_CODE, &device.user_code)?;
        storage::set(auth::K_INTERVAL, &device.interval.to_string())?;
        auth::start_polling(device.interval)?;
        host::open_url(auth::VERIFICATION_URI)?;
        // The code where it cannot be missed, and in the clipboard for a paste.
        self.set_status(
            &device.user_code,
            &format!("Enter this code at {} — waiting for GitHub's approval", auth::VERIFICATION_URI),
        );
        let copied = host::copy_to_clipboard(&device.user_code).is_ok();
        Ok(format!(
            "Open {} and enter the code {}{}. Approval is polled in the background; the suggestions start when it arrives.",
            auth::VERIFICATION_URI,
            device.user_code,
            if copied { " (copied to the clipboard)" } else { "" }
        ))
    }

    fn set_backend(&mut self, arg: Option<&str>) -> Result<String, Error> {
        let chosen = match arg {
            Some(a) => a.trim().to_owned(),
            None => host::pick(
                "Copilot Suggestions: Backend",
                &[
                    PickItem::new("copilot", "GitHub Copilot")
                        .description("Sign in with your GitHub account; needs a Copilot subscription"),
                    PickItem::new("openai", "OpenAI-compatible")
                        .description("OpenAI, DeepSeek, OpenRouter, LM Studio … with an API key"),
                    PickItem::new("ollama", "Ollama (local)")
                        .description("A local server at http://localhost:11434"),
                ],
            )?
            .ok_or(Error::Cancelled)?,
        };
        let backend = Backend::parse(&chosen)
            .ok_or_else(|| Error::Invalid(format!("unknown backend {chosen}: use copilot, openai or ollama")))?;
        storage::set("backend", backend.key())?;
        // An endpoint or model belongs to the backend it was typed for.
        let _ = storage::delete("endpoint");
        let _ = storage::delete("model");
        self.last_notice = None;
        Ok(format!("Suggestions now come from {}.", backend.label()))
    }

    fn set_endpoint(&mut self, arg: Option<&str>) -> Result<String, Error> {
        let Some(url) = arg_or_input(arg, "Endpoint URL (e.g. https://api.openai.com/v1)", &config_endpoint())? else {
            return Ok("Endpoint unchanged.".into());
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(Error::Invalid("give the endpoint URL, e.g. http://localhost:11434".into()));
        }
        storage::set("endpoint", &url)?;
        self.last_notice = None;
        // Reach for the new host once, from a command: this is the only place
        // the IDE can ask for permission to a host the manifest does not name,
        // so an "Always allow" here is what lets later suggestions through.
        let probe = HttpRequest::get(&url);
        Ok(match host::fetch(&probe) {
            Ok(r) => format!("Using {url} (it answered HTTP {}).", r.status),
            Err(Error::Denied(cap)) => {
                format!("Using {url}, but {cap} is not allowed yet — allow it when the IDE asks, or in Settings › Plugins › Copilot Suggestions.")
            }
            Err(Error::Cancelled) => format!("Using {url}."),
            Err(e) => format!("Using {url}, but it did not answer ({e})."),
        })
    }

    fn set_model(&mut self, arg: Option<&str>) -> Result<String, Error> {
        let Some(model) = arg_or_input(arg, "Model (as the backend lists it)", &config_model())? else {
            return Ok("Model unchanged.".into());
        };
        storage::set("model", &model)?;
        let _ = storage::delete(auth::K_MODEL);
        self.last_notice = None;
        Ok(format!("Using the model {model}."))
    }

    fn status(&self) -> String {
        let cfg = backend::config();
        let mut lines = vec![format!("Backend: {}", cfg.backend.label())];
        match cfg.backend {
            Backend::Copilot => lines.push(auth::status()),
            Backend::OpenAi => {
                lines.push(format!("Endpoint: {}", cfg.endpoint));
                if !host::secret_is_set("api-key") {
                    lines.push("API key: missing — set it in Settings › Plugins › Copilot Suggestions".into());
                }
            }
            Backend::Ollama => lines.push(format!("Endpoint: {}", cfg.endpoint)),
        }
        let model = if !cfg.model.is_empty() {
            cfg.model.clone()
        } else if cfg.backend == Backend::Copilot {
            storage::get(auth::K_MODEL)
                .ok()
                .flatten()
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "first chat model GitHub lists".into())
        } else {
            "(backend default)".into()
        };
        lines.push(format!("Model: {model}"));
        lines.push(format!("Suggestions: {}", if cfg.enabled { "on" } else { "off" }));
        if let Some(step) = &self.last_trace {
            lines.push(format!("Last step: {step}"));
        }
        lines.join("\n")
    }
}

fn config_endpoint() -> String {
    backend::config().endpoint
}

fn config_model() -> String {
    backend::config().model
}

impl Providers for CopilotPlugin {
    fn inline_completion(&mut self, doc: &Document, at: Position) -> Option<InlineSuggestion> {
        let cfg = backend::config();
        if !cfg.enabled {
            self.trace("skipped: suggestions are off".into());
            // Silence reads as "broken": say it once, and leave it standing
            // in the status bar where a dismissed notification cannot hide it.
            if self.last_notice.as_deref() != Some(OFF_NOTICE) {
                host::notify(NotificationLevel::Info, "Copilot Suggestions", OFF_NOTICE);
                self.last_notice = Some(OFF_NOTICE.into());
            }
            self.rest_status();
            return None;
        }
        let (prefix, suffix) = match backend::context(&cfg, doc, at) {
            Some(c) => c,
            None => {
                self.trace(format!(
                    "skipped: no suggestion point at {}:{} of a {} file (min {} chars)",
                    at.line, at.character, doc.language, cfg.min_chars
                ));
                return None;
            }
        };
        self.trace(format!(
            "asking for a suggestion at {}:{} of {} ({} chars before the caret, {} after)",
            at.line,
            at.character,
            doc.language,
            prefix.chars().count(),
            suffix.chars().count()
        ));
        let (endpoint, models) = match self.target(&cfg) {
            Ok(t) => t,
            // Superseded by the next keystroke: nothing to report.
            Err(Error::Cancelled) => {
                self.trace("stopped: the sign-in session request was superseded".into());
                return None;
            }
            Err(e) => {
                self.complain("GitHub Copilot", &Err(e));
                return None;
            }
        };
        // A model the endpoint refuses is skipped rather than asked for again
        // forever: the next one on the list gets the same question.
        let mut refused: Option<String> = None;
        let mut tried: Vec<String> = Vec::new();
        let mut candidates = models;
        let mut retried = false;
        loop {
            for model in candidates.iter() {
                if tried.iter().any(|t| t == model) || tried.len() >= 5 {
                    continue;
                }
                tried.push(model.to_owned());
                let (request, kind) = backend::request(&cfg, &endpoint, model, prefix, suffix);
                self.trace(format!("requesting {endpoint} with the model {model}"));
                match host::fetch(&request) {
                    Ok(r) if r.status == 200 => {
                        self.last_error = None;
                        if cfg.backend == Backend::Copilot
                            && storage::get(auth::K_MODEL).ok().flatten().as_deref() != Some(model.as_str())
                        {
                            // The model that works is the model asked for next time.
                            let _ = storage::set(auth::K_MODEL, model);
                            let _ = storage::set(auth::K_RANK, MODEL_RANK);
                        }
                        match backend::extract(kind, &r.text()) {
                            Ok(insert_text) => {
                                self.trace(format!("suggested {} characters", insert_text.chars().count()));
                                return Some(InlineSuggestion { insert_text, replace: None });
                            }
                            Err(why) => {
                                // "no suggestion" is the model declining, not a failure.
                                if why != "sent no suggestion" && why != "sent an empty suggestion" {
                                    host::log(LogLevel::Warn, &format!("copilot: {why}"));
                                }
                                self.trace(format!("the model answered, but sent nothing to insert: {why}"));
                                return None;
                            }
                        }
                    }
                    Ok(r) if r.status == 400 && r.text().contains("model_not_supported") => {
                        self.refuse_model(model);
                        refused = Some(format!("HTTP {}: {}", r.status, head(&r.text(), 200)));
                        self.trace(format!("the model {model} is not served here; trying the next one"));
                    }
                    // Superseded by the next keystroke: nothing to report.
                    Err(Error::Cancelled) => {
                        self.trace("stopped: superseded by the next keystroke".into());
                        return None;
                    }
                    other => {
                        let failure = other.map(|r| format!("HTTP {}: {}", r.status, head(&r.text(), 200)));
                        self.complain(&endpoint, &failure);
                        return None;
                    }
                }
            }
            // The remembered model may be one the endpoint no longer serves:
            // ask the inventory again, which now leaves the refused ones out.
            if refused.is_some() && !retried {
                retried = true;
                match self.copilot_models(&endpoint) {
                    Ok(m) => {
                        candidates = m;
                        continue;
                    }
                    Err(_) => break,
                }
            }
            break;
        }
        // Every model the account offered was refused.
        let why = refused.unwrap_or_else(|| "listed no model this plugin can ask".into());
        self.complain(&endpoint, &Ok(why));
        None
    }
}

impl Plugin for CopilotPlugin {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        if id == "status" {
            return Ok(Some(self.status()));
        }
        let msg = match id {
            "sign-in" => self.sign_in()?,
            "sign-out" => {
                auth::sign_out();
                self.rest_status();
                self.last_notice = None;
                "Signed out of GitHub Copilot.".into()
            }
            "toggle" => {
                let on = !backend::enabled();
                storage::set("enabled", if on { "true" } else { "false" })?;
                self.rest_status();
                self.last_notice = None;
                (if on { "Suggestions are on." } else { "Suggestions are off." }).into()
            }
            "set-backend" => self.set_backend(arg)?,
            "set-endpoint" => self.set_endpoint(arg)?,
            "set-model" => self.set_model(arg)?,
            _ => return Err(Error::NotFound(format!("command {id}"))),
        };
        // A new setting may fix (or change) the failure: tell again.
        self.last_error = None;
        host::notify(NotificationLevel::Info, "Copilot Suggestions", &msg);
        Ok(Some(msg))
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        for event in events {
            match event {
                Event::Timer(id) if id.as_str() == auth::TIMER_ID => {
                    if let Some((level, notice)) = auth::advance() {
                        // The flow ended: the code leaves the status bar.
                        self.rest_status();
                        self.last_notice = None;
                        self.last_error = None;
                        host::notify(level, "Copilot: Sign In", &notice);
                    }
                }
                _ => {}
            }
        }
    }
}

register_plugin!(CopilotPlugin, providers);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::HttpResponse;
    use openidea_plugin::mock::MockHost;
    use std::cell::Cell;

    fn doc(text: &str) -> Document {
        Document { path: "/p/a.rs".into(), language: "rust".into(), version: 1, text: text.into() }
    }

    fn json_response(status: u16, body: impl AsRef<str>) -> HttpResponse {
        HttpResponse { status, headers: vec![], body: body.as_ref().as_bytes().to_vec() }
    }

    #[test]
    fn ollama_completes_between_prefix_and_suffix() {
        let host = MockHost::install().with_capabilities(&["storage", "net:localhost"]);
        host.set_setting("backend", "\"ollama\"");
        host.on_fetch(|r| {
            assert_eq!(r.url, "http://localhost:11434/v1/completions");
            let body: serde_json::Value = serde_json::from_slice(r.body.as_ref().unwrap()).unwrap();
            assert_eq!(body["prompt"], "fn add(a: i32, b: i32) -> i32 {\n    ");
            assert_eq!(body["suffix"], "\n}\n");
            assert_eq!(body["model"], "qwen2.5-coder:1.5b");
            Ok(json_response(200, r#"{"choices":[{"text":"a + b\n"}]}"#))
        });
        let mut p = CopilotPlugin::default();
        let s = p.inline_completion(&doc("fn add(a: i32, b: i32) -> i32 {\n    \n}\n"), Position::new(1, 4)).unwrap();
        assert_eq!(s.insert_text, "a + b");
    }

    /// The model list is a detour, not a gate: a refusal must be logged with
    /// its reason and must still leave the user with a suggestion.
    #[test]
    fn a_refused_model_list_falls_back_to_a_known_model() {
        let host = MockHost::install()
            .with_capabilities(&["storage", "secrets", "net:api.individual.githubcopilot.com"]);
        host.set_setting("backend", "\"copilot\"");
        host.declare_secret("copilot-session-token");
        host.set_secret("copilot-session-token", "sess-9");
        storage::set("copilot.endpoint", "https://api.individual.githubcopilot.com").unwrap();
        storage::set("copilot.session-expires", &now_plus(3600).to_string()).unwrap();
        host.on_fetch(|r| {
            if r.url.ends_with("/models") {
                assert!(r.headers.contains(&("Authorization".into(), "Bearer sess-9".into())));
                assert!(r.headers.contains(&("Editor-Plugin-Version".into(), auth::EDITOR.into())));
                assert!(r.headers.contains(&("Copilot-Integration-Id".into(), "vscode-chat".into())));
                return Ok(json_response(400, r#"{"message":"Unsupported editor version"}"#));
            }
            let body: serde_json::Value = serde_json::from_slice(r.body.as_ref().unwrap()).unwrap();
            assert_eq!(body["model"], "gpt-4o", "the fallback id is what goes out");
            Ok(json_response(200, r#"{"choices":[{"message":{"content":"still works"}}]}"#))
        });
        let mut p = CopilotPlugin::default();
        let s = p.inline_completion(&doc("let x = "), Position::new(0, 8)).unwrap_or_else(|| {
            panic!("no suggestion; logs={:?} notes={:?}", host.logs(), host.notifications())
        });
        assert_eq!(s.insert_text, "still works");
        assert!(host.logs().iter().any(|(_, m)| m.contains("HTTP 400")), "the refusal is logged: {:?}", host.logs());
        // Asked once, remembered: the refused list is not re-asked per keystroke.
        assert!(p.inline_completion(&doc("let y = "), Position::new(0, 8)).is_some());
        assert_eq!(host.requests().iter().filter(|r| r.url.ends_with("/models")).count(), 1);
        assert_eq!(storage::get(auth::K_MODEL).unwrap().unwrap(), "gpt-4o");
    }

    /// The inventory's first entry can be a model the endpoint will not serve
    /// (`model_not_supported`); the next one on the list gets the question.
    #[test]
    fn a_model_the_endpoint_refuses_makes_way_for_the_next_one() {
        let host = MockHost::install()
            .with_capabilities(&["storage", "secrets", "net:api.individual.githubcopilot.com"]);
        host.set_setting("backend", "\"copilot\"");
        host.declare_secret("copilot-session-token");
        host.set_secret("copilot-session-token", "sess-7");
        storage::set("copilot.endpoint", "https://api.individual.githubcopilot.com").unwrap();
        storage::set("copilot.session-expires", &now_plus(3600).to_string()).unwrap();
        // What the earlier build remembered: the inventory's first entry.
        storage::set(auth::K_MODEL, "albatross").unwrap();
        host.on_fetch(|r| {
            if r.url.ends_with("/models") {
                return Ok(json_response(
                    200,
                    r#"{"data":[
                        {"id":"albatross","model_picker_enabled":true,"supported_endpoints":["/chat/completions"],
                         "capabilities":{"type":"chat"},"policy":{"state":"enabled"}},
                        {"id":"gpt-4o","model_picker_enabled":false,"capabilities":{"type":"chat"}}
                    ]}"#,
                ));
            }
            let body: serde_json::Value = serde_json::from_slice(r.body.as_ref().unwrap()).unwrap();
            if body["model"] == "albatross" {
                return Ok(json_response(
                    400,
                    r#"{"error":{"message":"The requested model is not supported.","code":"model_not_supported"}}"#,
                ));
            }
            assert_eq!(body["model"], "gpt-4o", "the second candidate is asked");
            Ok(json_response(200, r#"{"choices":[{"message":{"content":"works"}}]}"#))
        });
        let mut p = CopilotPlugin::default();
        let s = p.inline_completion(&doc("let x = "), Position::new(0, 8)).unwrap_or_else(|| {
            panic!("no suggestion; logs={:?} notes={:?}", host.logs(), host.notifications())
        });
        assert_eq!(s.insert_text, "works");
        assert!(
            host.notifications().is_empty(),
            "the refusal heals itself, with no advice the user cannot act on: {:?}",
            host.notifications()
        );
        let chats: Vec<String> =
            host.requests().iter().filter(|r| r.url.ends_with("/chat/completions")).map(|r| r.url.clone()).collect();
        assert_eq!(chats.len(), 2, "the refused model is tried once, then the next: {chats:?}");
        assert!(host.logs().iter().any(|(_, m)| m.contains("not served here")), "{:?}", host.logs());
        assert_eq!(storage::get(auth::K_MODEL).unwrap().unwrap(), "gpt-4o", "the working model is remembered");
        assert!(storage::get(auth::K_MODEL_SKIP).unwrap().unwrap().contains("albatross"), "and the refused one is not asked again");

        // Next keystroke: straight to the model that works, no model list.
        assert!(p.inline_completion(&doc("let y = "), Position::new(0, 8)).is_some());
        assert_eq!(host.requests().iter().filter(|r| r.url.ends_with("/models")).count(), 1);
        assert_eq!(
            host.requests().iter().filter(|r| r.url.ends_with("/chat/completions")).count(),
            3
        );
    }

    #[test]
    fn copilot_sends_the_session_secret_and_the_copilot_headers() {
        let host = MockHost::install()
            .with_capabilities(&["storage", "secrets", "net:api.individual.githubcopilot.com"]);
        host.set_setting("backend", "\"copilot\"");
        host.set_setting("model", "\"gpt-4o\"");
        storage::set("copilot.endpoint", "https://api.individual.githubcopilot.com").unwrap();
        storage::set("copilot.session-expires", &(now_plus(3600)).to_string()).unwrap();
        host.set_secret("copilot-session-token", "sess-123");
        host.on_fetch(|r| {
            assert_eq!(r.url, "https://api.individual.githubcopilot.com/chat/completions");
            assert!(r.headers.contains(&("Authorization".into(), "Bearer sess-123".into())));
            assert!(r.headers.contains(&("Copilot-Integration-Id".into(), "vscode-chat".into())));
            let body: serde_json::Value = serde_json::from_slice(r.body.as_ref().unwrap()).unwrap();
            assert_eq!(body["model"], "gpt-4o");
            assert!(body["messages"][1]["content"].as_str().unwrap().contains("<cursor/>"));
            Ok(json_response(200, r#"{"choices":[{"message":{"content":"a + b"}}]}"#))
        });
        let mut p = CopilotPlugin::default();
        let s = p.inline_completion(&doc("let x = "), Position::new(0, 8)).unwrap_or_else(|| {
            panic!("no suggestion; logs={:?} notes={:?}", host.logs(), host.notifications())
        });
        assert_eq!(s.insert_text, "a + b");
        // The GitHub token was never needed: the session was still fresh.
        assert_eq!(host.requests().len(), 1);
    }

    #[test]
    fn copilot_refreshes_a_stale_session_before_asking() {
        let host = MockHost::install()
            .with_capabilities(&["storage", "secrets", "net:api.github.com", "net:api.individual.githubcopilot.com"]);
        host.set_setting("backend", "\"copilot\"");
        host.set_setting("model", "\"gpt-4o\"");
        host.declare_secret("copilot-session-token");
        host.set_secret("copilot-github-token", "gho-token");
        storage::set("copilot.endpoint", "https://api.individual.githubcopilot.com").unwrap();
        storage::set("copilot.session-expires", &now_plus(10).to_string()).unwrap();
        host.on_fetch({
            let exchanged = Cell::new(false);
            move |r| {
                if r.url.contains("copilot_internal/v2/token") {
                    assert!(r.headers.contains(&("Authorization".into(), "Bearer gho-token".into())));
                    exchanged.set(true);
                    return Ok(json_response(
                        200,
                        format!(
                            r#"{{"token":"fresh","expires_at":{},"endpoints":{{"api":"https://api.individual.githubcopilot.com"}}}}"#,
                            now_plus(3600)
                        ),
                    ));
                }
                assert!(exchanged.get(), "the session is renewed before the suggestion goes out");
                Ok(json_response(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#))
            }
        });
        let mut p = CopilotPlugin::default();
        let s = p.inline_completion(&doc("let x = "), Position::new(0, 8)).unwrap();
        assert_eq!(s.insert_text, "ok");
        let urls: Vec<String> = host.requests().iter().map(|r| r.url.clone()).collect();
        assert!(urls[0].contains("copilot_internal/v2/token"), "{urls:?}");
        assert!(urls[1].ends_with("/chat/completions"), "{urls:?}");
        assert_eq!(storage::get("copilot.session-expires").unwrap().unwrap(), now_plus(3600).to_string());
    }

    #[test]
    fn device_sign_in_shows_a_code_and_polls_until_the_session_exists() {
        let host = MockHost::install().with_capabilities(&[
            "storage",
            "secrets",
            "clipboard",
            "net:github.com",
            "net:api.github.com",
            "net:api.individual.githubcopilot.com",
        ]);
        host.set_setting("backend", "\"copilot\"");
        host.set_setting("model", "\"gpt-4o\"");
        host.declare_secret("copilot-github-token");
        host.declare_secret("copilot-session-token");
        let polls = Cell::new(0);
        host.on_fetch(move |r| {
            if r.url.contains("login/device/code") {
                Ok(json_response(
                    200,
                    r#"{"device_code":"dev-1","user_code":"ABCD-1234","verification_uri":"https://github.com/login/device","expires_in":900,"interval":5}"#,
                ))
            } else if r.url.contains("login/oauth/access_token") {
                let n = polls.get();
                polls.set(n + 1);
                if n == 0 {
                    Ok(json_response(200, r#"{"error":"authorization_pending"}"#))
                } else {
                    Ok(json_response(200, r#"{"access_token":"gho-secret","token_type":"bearer"}"#))
                }
            } else if r.url.contains("copilot_internal/v2/token") {
                assert!(r.headers.contains(&("Authorization".into(), "Bearer gho-secret".into())));
                Ok(json_response(
                    200,
                    format!(
                        r#"{{"token":"sess","expires_at":{},"endpoints":{{"api":"https://api.individual.githubcopilot.com"}}}}"#,
                        now_plus(3600)
                    ),
                ))
            } else if r.url.ends_with("/chat/completions") {
                assert!(r.headers.contains(&("Authorization".into(), "Bearer sess".into())));
                Ok(json_response(200, r#"{"choices":[{"message":{"content":"42"}}]}"#))
            } else {
                Err(Error::Failed(format!("unexpected request {}", r.url)))
            }
        });

        let mut p = CopilotPlugin::default();
        let message = p.run_command("sign-in", &host.invocation(), None).unwrap().unwrap();
        assert!(message.contains("ABCD-1234"), "{message}");
        assert!(message.contains("copied to the clipboard"), "{message}");
        assert_eq!(host.clipboard().as_deref(), Some("ABCD-1234"), "paste it straight into the browser");
        assert_eq!(host.status_items()["copilot-status"].text, "ABCD-1234", "the code stays where it can be seen");
        assert_eq!(host.opened_urls(), ["https://github.com/login/device"]);
        assert!(host.timers().contains_key(auth::TIMER_ID), "polling is scheduled");
        assert!(host.storage().contains_key(auth::K_DEVICE), "the device code is remembered for the polls");

        // First poll: still pending, so it polls again.
        let event = host.fire_timer(auth::TIMER_ID).expect("a pending timer");
        p.handle_events(&[event], &host.invocation());
        assert!(host.timers().contains_key(auth::TIMER_ID), "pending keeps polling");
        assert!(!host.storage().contains_key(auth::K_ENDPOINT), "no session while pending");

        // Second poll: approved, the session exists now.
        let event = host.fire_timer(auth::TIMER_ID).expect("a pending timer");
        p.handle_events(&[event], &host.invocation());
        assert!(!host.timers().contains_key(auth::TIMER_ID), "the flow is over");
        assert_eq!(host.status_items()["copilot-status"].text, "Copilot", "the code leaves the status bar");
        assert!(!host.storage().contains_key(auth::K_DEVICE), "the device code is forgotten");
        assert_eq!(storage::get(auth::K_ENDPOINT).unwrap().unwrap(), "https://api.individual.githubcopilot.com");

        let s = p.inline_completion(&doc("let x = "), Position::new(0, 8)).unwrap();
        assert_eq!(s.insert_text, "42");

        // Signing out forgets everything.
        p.run_command("sign-out", &host.invocation(), None).unwrap();
        assert!(storage::get(auth::K_ENDPOINT).unwrap().is_none());
    }

    #[test]
    fn without_a_sign_in_it_asks_once_and_stays_quiet() {
        let host = MockHost::install().with_capabilities(&["storage"]);
        host.set_setting("backend", "\"copilot\"");
        let mut p = CopilotPlugin::default();
        assert!(p.inline_completion(&doc("let x = "), Position::new(0, 8)).is_none());
        assert!(p.inline_completion(&doc("let y = "), Position::new(0, 8)).is_none());
        assert!(host.requests().is_empty(), "nothing is sent before sign-in");
        let notes = host.notifications();
        assert_eq!(notes.len(), 1, "once, not per keystroke: {notes:?}");
        assert!(notes[0].body.contains("Sign In to GitHub"), "{}", notes[0].body);
    }

    #[test]
    fn a_denied_network_says_which_permission_to_grant_once() {
        let host = MockHost::install().with_capabilities(&["storage"]);
        host.set_setting("backend", "\"ollama\"");
        let mut p = CopilotPlugin::default();
        assert!(p.inline_completion(&doc("let x = "), Position::new(0, 8)).is_none());
        assert!(p.inline_completion(&doc("let y = "), Position::new(0, 8)).is_none());
        let notes = host.notifications();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].body.contains("net:localhost"), "{}", notes[0].body);
    }

    #[test]
    fn cancelled_or_disabled_requests_are_silent() {
        let host = MockHost::install().with_capabilities(&["storage", "net:localhost"]);
        host.set_setting("backend", "\"ollama\"");
        host.on_fetch(|_| Err(Error::Cancelled));
        let mut p = CopilotPlugin::default();
        assert!(p.inline_completion(&doc("let x = "), Position::new(0, 8)).is_none());
        assert!(
            host.logs().iter().all(|(_, m)| m.starts_with("copilot: asking")
                || m.starts_with("copilot: requesting")
                || m.starts_with("copilot: stopped")),
            "a cancelled request is only a trace, never an error: {:?}",
            host.logs()
        );
        assert!(host.notifications().is_empty());

        storage::set("enabled", "false").unwrap();
        assert!(p.inline_completion(&doc("let x = "), Position::new(0, 8)).is_none());
        assert!(p.inline_completion(&doc("let y = "), Position::new(0, 8)).is_none());
        assert_eq!(host.requests().len(), 1, "disabled: no further request");
        let notes = host.notifications();
        assert_eq!(notes.len(), 1, "said once, not per keystroke: {notes:?}");
        assert!(notes[0].body.contains("Suggestions are off"), "{}", notes[0].body);
        assert_eq!(
            host.status_items()["copilot-status"].text,
            "Copilot off",
            "and left standing where a dismissed notification cannot hide it"
        );
    }

    #[test]
    fn commands_switch_backend_endpoint_and_model() {
        let host = MockHost::install().with_capabilities(&["storage", "net:localhost"]);
        let mut p = CopilotPlugin::default();
        p.run_command("set-backend", &host.invocation(), Some("ollama")).unwrap();
        assert_eq!(backend::config().backend, Backend::Ollama);

        p.run_command("set-endpoint", &host.invocation(), Some(" http://127.0.0.1:11434 ")).unwrap();
        assert_eq!(backend::config().endpoint, "http://127.0.0.1:11434");

        p.run_command("set-model", &host.invocation(), Some("qwen2.5-coder:7b")).unwrap();
        assert_eq!(backend::config().model, "qwen2.5-coder:7b");

        // Switching backend drops the endpoint and model it was typed for.
        p.run_command("set-backend", &host.invocation(), Some("openai")).unwrap();
        assert_eq!(backend::config().endpoint, "https://api.openai.com/v1");
        assert_eq!(backend::config().model, "gpt-4o-mini");

        assert!(p.run_command("set-endpoint", &host.invocation(), Some("ftp://nope")).is_err());
        assert!(p.run_command("set-backend", &host.invocation(), Some("gemini")).is_err());

        p.run_command("toggle", &host.invocation(), None).unwrap();
        assert!(!backend::config().enabled);
        let status = p.run_command("status", &host.invocation(), None).unwrap().unwrap();
        assert!(status.contains("OpenAI-compatible") && status.contains("off"), "{status}");
    }

    #[test]
    fn storage_overrides_the_settings_page() {
        let host = MockHost::install().with_capabilities(&["storage"]);
        host.set_setting("backend", "\"ollama\"");
        host.set_setting("minChars", "5");
        assert_eq!(backend::config().backend, Backend::Ollama);
        assert_eq!(backend::config().min_chars, 5);
        storage::set("backend", "openai").unwrap();
        assert_eq!(backend::config().backend, Backend::OpenAi);
    }

    #[test]
    fn context_is_only_asked_where_a_suggestion_fits() {
        let host = MockHost::install().with_capabilities(&["storage"]);
        let cfg = backend::config();
        assert!(backend::context(&cfg, &doc("let abc = d;"), Position::new(0, 5)).is_none(), "mid-word");
        assert!(backend::context(&cfg, &doc("call(x)"), Position::new(0, 6)).is_some(), "before `)`");
        assert!(backend::context(&cfg, &doc("l"), Position::new(0, 1)).is_none(), "one character");
        host.set_setting("minChars", "1");
        let cfg = backend::config();
        assert!(backend::context(&cfg, &doc("l"), Position::new(0, 1)).is_some(), "one character, asked for");
        host.set_setting("disabledLanguages", "\"rust\"");
        let cfg = backend::config();
        assert!(backend::context(&cfg, &doc("let x = "), Position::new(0, 8)).is_none(), "disabled language");
    }

    #[test]
    fn answers_are_cleaned_into_insertable_text() {
        use backend::{Kind, extract};
        assert_eq!(extract(Kind::Chat, r#"{"choices":[{"message":{"content":"a + b"}}]}"#).unwrap(), "a + b");
        assert_eq!(extract(Kind::Completions, r#"{"choices":[{"text":"a + b\n"}]}"#).unwrap(), "a + b");
        assert_eq!(
            extract(Kind::Chat, r#"{"choices":[{"message":{"content":"```rust\nx += 1;\n```"}}]}"#).unwrap(),
            "x += 1;"
        );
        assert_eq!(
            extract(Kind::Chat, r#"{"choices":[{"message":{"content":"\n    next();"}}]}"#).unwrap(),
            "    next();"
        );
        assert!(extract(Kind::Chat, r#"{"error":{"message":"model not found"}}"#).unwrap_err().contains("model not found"));
        assert!(extract(Kind::Chat, r#"{"choices":[]}"#).is_err());
        assert!(extract(Kind::Chat, "not json").is_err());
        // A search model wraps what it produces; the wrapper is not code.
        assert_eq!(
            extract(Kind::Chat, r#"{"choices":[{"message":{"content":"    var coba <final_answer>\n</final_answer>"}}]}"#)
                .unwrap(),
            "    var coba"
        );
    }

    /// Search and agentic models answer with markers instead of code: they
    /// belong at the end of the list, whatever the inventory says first.
    #[test]
    fn the_inventory_is_ranked_for_code_not_for_search() {
        let models = backend::parse_models(
            r#"{"data":[
                {"id":"copilot-search-a","model_picker_enabled":true,"supported_endpoints":["/chat/completions"],"capabilities":{"type":"chat"}},
                {"id":"gpt-5-codex","supported_endpoints":["/chat/completions"],"capabilities":{"type":"chat"}},
                {"id":"claude-sonnet-4.5","capabilities":{"type":"chat"}},
                {"id":"text-embedding-3-small","capabilities":{"type":"embeddings"}}
            ]}"#,
        );
        assert_eq!(models.first().map(String::as_str), Some("gpt-5-codex"), "{models:?}");
        assert_eq!(models.last().map(String::as_str), Some("copilot-search-a"), "{models:?}");
        assert!(!models.iter().any(|m| m.starts_with("text-embedding")), "{models:?}");
    }

    /// A model remembered by an older ranking is not trusted forever.
    #[test]
    fn a_model_remembered_by_an_older_ranking_is_chosen_again() {
        let host = MockHost::install()
            .with_capabilities(&["storage", "secrets", "net:api.individual.githubcopilot.com"]);
        host.set_setting("backend", "\"copilot\"");
        host.declare_secret("copilot-session-token");
        host.set_secret("copilot-session-token", "sess-3");
        storage::set("copilot.endpoint", "https://api.individual.githubcopilot.com").unwrap();
        storage::set("copilot.session-expires", &now_plus(3600).to_string()).unwrap();
        // What the earlier, blander ranking settled on.
        storage::set(auth::K_MODEL, "copilot-search-a").unwrap();
        host.on_fetch(|r| {
            if r.url.ends_with("/models") {
                return Ok(json_response(
                    200,
                    r#"{"data":[
                        {"id":"copilot-search-a","model_picker_enabled":true,"supported_endpoints":["/chat/completions"],"capabilities":{"type":"chat"}},
                        {"id":"gpt-5-codex","supported_endpoints":["/chat/completions"],"capabilities":{"type":"chat"}}
                    ]}"#,
                ));
            }
            let body: serde_json::Value = serde_json::from_slice(r.body.as_ref().unwrap()).unwrap();
            assert_eq!(body["model"], "gpt-5-codex", "the search model is not asked first: {}", body["model"]);
            Ok(json_response(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#))
        });
        let mut p = CopilotPlugin::default();
        let s = p.inline_completion(&doc("let x = "), Position::new(0, 8)).unwrap_or_else(|| {
            panic!("no suggestion; logs={:?} notes={:?}", host.logs(), host.notifications())
        });
        assert_eq!(s.insert_text, "ok");
        assert_eq!(host.requests().iter().filter(|r| r.url.ends_with("/models")).count(), 1);
        assert_eq!(storage::get(auth::K_MODEL).unwrap().unwrap(), "gpt-5-codex");
    }

    fn now_plus(seconds: u64) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + seconds
    }
}
