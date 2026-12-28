mod balances;
mod control;
pub use control::Store;
pub mod keys;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Definitions {
    providers: Vec<Provider>,
    models: Vec<Model>,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Provider {
    display_name: String,
    id: String,
    kind: String,
    owned_by: String,
    base_url: String,
    variant_of: String,
    protocol: String,
    keyless: bool,
    auth_mode: String,
    credential: Option<Credential>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Credential {
    #[serde(rename = "keychainServices")]
    services: Vec<String>,
    file: String,
    environment: Vec<String>,
    #[serde(rename = "legacyFiles")]
    legacy: Vec<String>,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Model {
    display_name: String,
    description: String,
    listed: bool,
    default_effort: String,
    reasoning_levels: Vec<Value>,
    auto_compact: Option<u64>,
    request_profile: Option<String>,
    priority: Option<u64>,
    input_modalities: Vec<String>,
    multi_agent_version: Option<String>,
    context_window: Option<u64>,
    slug: String,
    provider: String,
    upstream_model: String,
}
#[derive(Deserialize)]
struct Picker {
    models: Vec<Slug>,
}
#[derive(Deserialize)]
struct Slug {
    #[serde(default, alias = "inputModalities")]
    input_modalities: Vec<String>,
    #[serde(default, alias = "contextWindow")]
    context_window: Option<u64>,
    #[serde(default)]
    display_name: String,
    slug: String,
}
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Wire {
    Native,
    Responses,
    Chat,
    Messages,
}
pub struct Route {
    pub wire: Wire,
    pub provider: String,
    pub upstream: String,
    pub base: String,
    pub key: Option<String>,
}
pub struct Catalog {
    pub dir: PathBuf,
    windows: HashMap<String, u64>,
    labels: HashMap<String, String>,
    providers: HashMap<String, Provider>,
    models: HashMap<String, Model>,
    pub listed: Vec<Value>,
    pub(super) image_models: HashSet<String>,
    native: HashSet<String>,
    pub caller: String,
    pub internal: String,
    pub enabled: HashSet<String>,
}
pub fn read(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn secret(path: &Path) -> Result<String> {
    let s = fs::read_to_string(path)?.trim().to_owned();
    ensure!(
        !s.is_empty() && !s.contains(['\n', '\r']),
        "invalid credential"
    );
    Ok(s)
}
fn retired(id: &str) -> bool {
    matches!(
        id.rsplit('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "ox-alpha" | "ox-alpha-free" | "stealth-ox-alpha" | "x-preview-f" | "x-preview-f-free"
    )
}
impl Catalog {
    pub fn load(dir: PathBuf) -> Result<Self> {
        let caller = secret(&dir.join("caller-secret"))?;
        ensure!(
            caller.len() >= 32
                && caller
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
            "invalid caller key"
        );
        let internal = secret(&dir.join("internal-secret"))?;
        let mut providers = HashMap::new();
        let mut models = HashMap::new();
        let defs: Vec<Definitions> =
            serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/registry.json")))?;
        for d in defs {
            for p in d.providers {
                providers.insert(p.id.clone(), p);
            }
            for m in d.models {
                models.insert(m.slug.clone(), m);
            }
        }
        let user = dir.join("user-models.json");
        if user.exists() {
            for m in serde_json::from_slice::<Definitions>(&fs::read(user)?)?.models {
                let mut m = m;
                m.multi_agent_version = None;
                models.entry(m.slug.clone()).or_insert(m);
            }
        }
        models.retain(|slug, m| !retired(slug) && !retired(&m.upstream_model));
        let enabled =
            serde_json::from_value(read(&dir.join("enabled-providers.json"))?["providers"].take())?;
        let picker: Picker = serde_json::from_slice(&fs::read(dir.join("merged-models.json"))?)?;
        let mut windows = HashMap::new();
        let mut labels = HashMap::new();
        let mut image_models = HashSet::new();
        let mut native = HashSet::new();
        let listed = picker
            .models
            .into_iter()
            .filter(|m| !retired(&m.slug))
            .map(|m| {
                if m.input_modalities.iter().any(|k| k == "image") {
                    image_models.insert(m.slug.clone());
                }
                if let Some(limit) = m.context_window.filter(|n| *n > 0) {
                    windows.insert(m.slug.clone(), limit);
                }
                if !m.display_name.is_empty() {
                    labels.insert(m.slug.clone(), m.display_name);
                }
                let owner = if let Some(model) = models.get(&m.slug) {
                    providers
                        .get(&model.provider)
                        .map(|p| p.owned_by.as_str())
                        .unwrap_or("unknown")
                } else if !m.slug.contains('/') {
                    native.insert(m.slug.clone());
                    "openai"
                } else {
                    "unknown"
                };
                json!({"id":m.slug,"object":"model","owned_by":owner})
            })
            .collect();
        Ok(Self {
            dir,
            windows,
            labels,
            providers,
            models,
            listed,
            image_models,
            native,
            caller,
            internal,
            enabled,
        })
    }
    pub fn route(&self, slug: &str, credentials: bool) -> Result<Route> {
        ensure!(!retired(slug), "retired model");
        if self.native.contains(slug)
            || matches!(slug, "gpt-5.4-mini" | "gpt-image-2" | "web-search")
        {
            return Ok(Route {
                provider: "openai".into(),
                wire: Wire::Native,
                base: "https://chatgpt.com/backend-api/codex".into(),
                upstream: slug.into(),
                key: None,
            });
        }
        let m = self.models.get(slug).context("unknown model")?;
        let p = self
            .providers
            .get(&m.provider)
            .context("unknown provider")?;
        let family = if p.variant_of.is_empty() {
            &p.id
        } else {
            &p.variant_of
        };
        ensure!(
            self.enabled.contains(family) || self.enabled.contains(&p.id),
            "disabled provider"
        );
        if p.kind == "oauth" {
            let (wire, base) = crate::oauth::endpoint(&p.id).context("unsupported OAuth client")?;
            ensure!(
                !credentials || crate::oauth::available(&self.dir, &p.id),
                "sign-in required"
            );
            return Ok(Route {
                provider: p.id.clone(),
                wire,
                upstream: m.upstream_model.clone(),
                base: base.into(),
                key: None,
            });
        }
        ensure!(
            p.kind == "openai-compatible" && !m.upstream_model.is_empty(),
            "unsupported deployment"
        );
        let url = reqwest::Url::parse(&p.base_url)?;
        ensure!(
            url.scheme() == "https" || url.host_str() == Some("127.0.0.1"),
            "invalid endpoint"
        );
        let wire = match p.protocol.as_str() {
            "anthropic" => Wire::Messages,
            "openai-responses" => Wire::Responses,
            "" | "openai" => Wire::Chat,
            _ => anyhow::bail!("unknown wire format"),
        };
        let key = if credentials && !p.keyless && p.auth_mode != "anonymous" {
            let c = p.credential.as_ref().context("missing credential")?;
            let vault = keys::host(&self.dir).then_some(&keys::System as &dyn keys::Vault);
            Some(c.resolve(&self.dir, vault).context("missing key")?)
        } else {
            None
        };
        Ok(Route {
            provider: p.id.clone(),
            wire,
            upstream: m.upstream_model.clone(),
            base: p.base_url.trim_end_matches('/').into(),
            key,
        })
    }
    pub fn apply_profile(&self, slug: &str, body: &mut Value) {
        let Some(profile) = self
            .models
            .get(slug)
            .and_then(|m| m.request_profile.as_deref())
        else {
            return;
        };
        if matches!(
            profile,
            "auto-tool-choice"
                | "deepseek-thinking"
                | "qwen-plan"
                | "ollama-cloud-auto-tool-choice"
        ) && body.get("tool_choice").is_some()
            && body["tool_choice"] != "none"
        {
            body["tool_choice"] = json!("auto")
        }
        match profile {
            "deepseek-thinking" => {
                body["thinking"] = json!({"type":"enabled"});
                body["reasoning_effort"] = json!(match body["reasoning_effort"].as_str() {
                    Some("low" | "minimal") => "low",
                    Some("xhigh" | "max" | "ultra") => "max",
                    _ => "high",
                });
                for k in [
                    "temperature",
                    "top_p",
                    "frequency_penalty",
                    "presence_penalty",
                ] {
                    body.as_object_mut().unwrap().remove(k);
                }
            }
            "deepseek-nonthinking" | "minimax-m3" => {
                body.as_object_mut().unwrap().remove("reasoning_effort");
                body["thinking"] =
                    json!({"type":if profile=="minimax-m3"{"adaptive"}else{"disabled"}});
                if profile == "minimax-m3" {
                    body["reasoning_split"] = json!(true);
                }
            }
            _ => {}
        }
    }
    pub fn local(&self, id: &str) -> bool {
        self.providers.get(id).is_some_and(|p| p.keyless)
    }
    pub fn family<'a>(&'a self, provider: &'a str) -> &'a str {
        self.providers
            .get(provider)
            .filter(|p| !p.variant_of.is_empty())
            .map_or(provider, |p| &p.variant_of)
    }
    pub fn candidate(
        &self,
        slug: &str,
        tokens: usize,
        image: bool,
        multi: bool,
    ) -> Option<(&str, bool, bool, u64)> {
        let m = self.models.get(slug)?;
        let p = self.providers.get(&m.provider)?;
        let limit = self
            .windows
            .get(slug)
            .copied()
            .or(m.context_window)
            .unwrap_or(131072);
        if limit < tokens as u64
            || image && !m.input_modalities.iter().any(|t| t == "image")
            || multi && m.multi_agent_version.as_deref() != Some("v2")
        {
            return None;
        }
        Some((
            self.family(&p.id),
            p.auth_mode == "anonymous",
            p.keyless,
            m.priority.unwrap_or(999),
        ))
    }
    pub fn window(&self, id: &str) -> u64 {
        self.windows.get(id).copied().unwrap_or(131072)
    }
    pub fn name(&self, slug: &str) -> String {
        self.labels
            .get(slug)
            .cloned()
            .unwrap_or_else(|| slug.to_string())
    }
    pub fn owner(&self, slug: &str) -> String {
        self.models
            .get(slug)
            .and_then(|m| self.providers.get(&m.provider))
            .map(|p| {
                self.providers
                    .get(&p.variant_of)
                    .unwrap_or(p)
                    .display_name
                    .clone()
            })
            .unwrap_or_else(|| {
                if self.native.contains(slug) {
                    "ChatGPT".to_string()
                } else {
                    slug.split('/').next().unwrap_or_default().into()
                }
            })
    }
    pub fn report(&self) -> Value {
        let mut counts = std::collections::BTreeMap::new();
        let mut unavailable = vec![];
        for item in &self.listed {
            let slug = item["id"].as_str().unwrap();
            match self.route(slug, false) {
                Ok(r) => *counts.entry(format!("{:?}", r.wire)).or_insert(0) += 1,
                Err(_) => unavailable.push(slug),
            }
        }
        json!({"catalog":self.listed.len(),"routes":counts,"unavailable":unavailable,"enabledProviders":self.enabled.len()})
    }
}
