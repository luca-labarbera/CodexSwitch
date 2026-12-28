use super::*;
use crate::{
    bridge::text,
    settings::{atomic, private_file},
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
fn strings(value: &Value) -> Result<BTreeSet<String>> {
    Ok(serde_json::from_value(value.clone())?)
}
fn load_or(path: &Path, default: Value) -> Result<Value> {
    if path.try_exists()? {
        read(path)
    } else {
        Ok(default)
    }
}
impl Catalog {
    pub fn init(dir: &Path) -> Result<()> {
        if !dir.exists() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir)?;
        }
        let lock = private_file(&dir.join(".catalog.lock"), false)?;
        lock.lock()?;
        for name in ["caller-secret", "internal-secret"] {
            let path = dir.join(name);
            if !path.try_exists()? {
                let mut f = private_file(&path, true)?;
                writeln!(
                    f,
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                )?;
                f.sync_all()?;
            }
        }
        for (name, data) in [
            (
                "enabled-providers.json",
                json!({"version":1,"providers":[]}),
            ),
            ("merged-models.json", json!({"models":[]})),
            (
                "model-picker.json",
                json!({"version":1,"hidden":[],"visible":[],"seeded":[]}),
            ),
            (
                "discovery-mode.json",
                json!({"version":1,"discovery":"disabled"}),
            ),
        ] {
            if !dir.join(name).try_exists()? {
                atomic(dir, name, &data)?
            }
        }
        Ok(())
    }
    pub fn provider_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.providers
            .get(id)
            .map(|p| p.display_name.as_str())
            .unwrap_or(if id == "openai" { "ChatGPT" } else { id })
    }
    pub fn providers(&self) -> Vec<Value> {
        let mut rows=self.providers.values().filter(|p|p.variant_of.is_empty()).map(|p|{
 json!({"id":p.id,"name":p.display_name,"enabled":self.enabled.contains(&p.id),"kind":if p.keyless{"local"}else if p.auth_mode=="anonymous"{"anonymous"}else{p.kind.as_str()},"models":self.models.values().filter(|m|m.listed&&self.family(&m.provider)==p.id).count()})
 }).collect::<Vec<_>>();
        rows.sort_by_key(|r| text(&r["name"]).to_lowercase());
        rows
    }
    pub fn inventory(&self) -> Vec<Value> {
        let mut rows=self.models.values().filter(|m|m.listed||self.listed.iter().any(|v|v["id"]==m.slug)).map(|m|{
 json!({"id":m.slug,"name":m.display_name,"upstream":m.upstream_model,"description":m.description,"inputModalities":m.input_modalities,"contextWindow":m.context_window,"multiAgentVersion":m.multi_agent_version,"defaultEffort":m.default_effort,"reasoningLevels":m.reasoning_levels.iter().filter_map(|v|v["effort"].as_str().or(v.as_str())).collect::<Vec<_>>(),"provider":self.family(&m.provider),"available":self.enabled.contains(self.family(&m.provider)),"visible":self.listed.iter().any(|v|v["id"]==m.slug)})
 }).collect::<Vec<_>>();
        rows.sort_by_key(|r| {
            (
                text(&r["name"]).to_lowercase(),
                text(&r["provider"]).to_lowercase(),
            )
        });
        rows
    }
    fn projected(&self, m: &Model, template: &Value) -> Value {
        let mut data = template.clone();
        if !data.is_object() {
            data = json!({})
        }
        let w = m.context_window.unwrap_or(131072).clamp(1024, 100_000_000);
        let fields = json!({"slug":m.slug,"display_name":m.display_name,"description":m.description,"priority":m.priority.unwrap_or(999),"visibility":"list","supported_in_api":true,"default_reasoning_level":if m.default_effort.is_empty(){"high"}else{&m.default_effort},"supported_reasoning_levels":m.reasoning_levels,"context_window":w,"max_context_window":w,"effective_context_window_percent":95,"auto_compact_token_limit":m.auto_compact.unwrap_or(w*9/10),"input_modalities":m.input_modalities,"service_tiers":[],"additional_speed_tiers":[],"default_service_tier":null,"availability_nux":null,"upgrade":null,"comp_hash":format!("rust-{}-v1",m.slug.replace('/',"-")),"prefer_websockets":false});
        data.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        data
    }
    fn update(&self, provider: Option<(&str, bool)>, model: Option<(&str, bool)>) -> Result<Value> {
        let lock = private_file(&self.dir.join(".catalog.lock"), false)?;
        lock.lock()?;
        let current = Self::load(self.dir.clone())?;
        let mut enabled = read(&self.dir.join("enabled-providers.json"))?;
        ensure!(enabled["version"] == 1, "unsupported providers format");
        let mut ids = strings(&enabled["providers"])?;
        if let Some((id, on)) = provider {
            ensure!(current.providers.contains_key(id), "unknown provider");
            let family = current.family(id);
            ids.retain(|p| current.family(p) != family);
            if on {
                ids.insert(family.into());
            }
            enabled["providers"] = json!(ids);
        }
        let mut merged = read(&self.dir.join("merged-models.json"))?;
        let old = merged["models"].as_array().context("missing catalog")?;
        let old_by_id = old
            .iter()
            .map(|m| (text(&m["slug"]), m))
            .collect::<BTreeMap<_, _>>();
        let picker_path = self.dir.join("model-picker.json");
        let mut picker = load_or(&picker_path, json!({"version":1,"hidden":[],"seeded":[] }))?;
        ensure!(picker["version"] == 1, "unsupported model picker");
        let mut hidden = strings(&picker["hidden"])?;
        let mut aliases = load_or(
            &self.dir.join("native-aliases.json"),
            json!({"version":1,"aliases":{}}),
        )?;
        let previous = aliases["aliases"]
            .as_object()
            .context("invalid alias file")?;
        let mut visible = if let Some(v) = picker.get("visible") {
            strings(v)?
        } else {
            old_by_id
                .keys()
                .filter(|s| !hidden.contains(**s))
                .map(|s| {
                    previous
                        .get(*s)
                        .and_then(|v| v.as_str())
                        .unwrap_or(s)
                        .to_string()
                })
                .collect()
        };
        let mut seeded = if let Some(v) = picker.get("seeded") {
            strings(v)?
        } else {
            BTreeSet::new()
        };
        if let Some(("*", on)) = model {
            for m in current
                .models
                .values()
                .filter(|m| m.listed && ids.contains(current.family(&m.provider)))
            {
                if on {
                    hidden.remove(&m.slug);
                    visible.insert(m.slug.clone());
                } else {
                    hidden.insert(m.slug.clone());
                    visible.remove(&m.slug);
                }
                seeded.insert(m.slug.clone());
            }
        } else if let Some((slug, on)) = model {
            ensure!(!retired(slug), "retired model");
            let m = current.models.get(slug).context("unknown external model")?;
            ensure!(
                !on || ids.contains(current.family(&m.provider)),
                "enable the provider first"
            );
            if on {
                hidden.remove(slug);
                visible.insert(slug.into());
            } else {
                hidden.insert(slug.into());
                visible.remove(slug);
            }
            seeded.insert(slug.into());
        }
        visible.retain(|id| !retired(id) && !hidden.contains(id));
        picker["visible"] = json!(visible);
        picker["hidden"] = json!(hidden);
        picker["seeded"] = json!(seeded);
        let signed_out = !previous.is_empty() || aliases["signedOut"] == true;
        let native = if signed_out {
            read(&self.dir.join("native-models.json"))?
        } else {
            Value::Null
        };
        let mut slots: Vec<_> = native["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["visibility"] == "list" && !text(&v["slug"]).is_empty())
            .collect();
        slots.sort_by_key(|v| {
            (
                v["priority"].as_u64().unwrap_or(999),
                text(&v["slug"]).to_owned(),
            )
        });
        if signed_out {
            ensure!(!slots.is_empty(), "no native slots for signed-out mode")
        }
        let mut result: Vec<Value> = old
            .iter()
            .filter(|m| {
                let id = text(&m["slug"]);
                !retired(id) && !current.models.contains_key(id)
            })
            .cloned()
            .collect();
        if signed_out {
            result.clear()
        }
        let template = result
            .iter()
            .find(|m| m["base_instructions"].is_string())
            .or_else(|| slots.first().copied())
            .cloned()
            .unwrap_or(json!({}));
        let mut external = Vec::new();
        for id in &visible {
            let Some(m) = current.models.get(id) else {
                continue;
            };
            if !ids.contains(current.family(&m.provider)) {
                continue;
            }
            let row = old_by_id
                .get(id.as_str())
                .map(|v| (*v).clone())
                .unwrap_or_else(|| current.projected(m, &template));
            external.push(row)
        }
        external.sort_by_key(|m| {
            (
                m["priority"].as_u64().unwrap_or(999),
                text(&m["slug"]).to_owned(),
            )
        });
        let external_ids = external
            .iter()
            .map(|m| text(&m["slug"]).to_owned())
            .collect::<Vec<_>>();
        let mut writes = vec![];
        if signed_out {
            ensure!(
                !external.is_empty(),
                "signed-out mode needs a visible model"
            );
            let mut used = BTreeSet::new();
            let mut next = serde_json::Map::new();
            for slot in slots {
                let id = text(&slot["slug"]);
                let prior = previous
                    .get(id)
                    .and_then(|mapped| external_ids.iter().position(|k| k == mapped));
                // Keep surviving assignments even when an earlier slot becomes free.
                let index = prior.filter(|i| !used.contains(i)).or_else(|| {
                    external_ids.iter().enumerate().position(|(idx, k)| {
                        !used.contains(&idx) && !previous.values().any(|v| v == k)
                    })
                });
                let Some(index) = index else { continue };
                used.insert(index);
                next.insert(id.to_string(), json!(external_ids[index]));
                let mut row = external[index].clone();
                row["slug"] = json!(id);
                result.push(row);
            }
            result.extend(
                external
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| !used.contains(i))
                    .map(|(_, m)| m),
            );
            aliases["aliases"] = Value::Object(next);
            aliases["signedOut"] = json!(true);
            writes.push(("native-aliases.json", aliases));
        } else {
            result.extend(external);
        }
        for name in ["gemini-models.json", "dsh-models.json"] {
            let path = self.dir.join(name);
            if !path.try_exists()? {
                continue;
            }
            let mut doc = read(&path)?;
            ensure!(doc["models"].is_array(), "invalid client catalog");
            let mut ids = external_ids.clone();
            let shared = keys::discovery(&self.dir)
                && read(&self.dir.join("native-session-consent.json"))
                    .is_ok_and(|v| v["version"] == 1 && v["sharing"] == "enabled");
            if shared && !signed_out {
                let auth = if keys::host(&self.dir) {
                    self.dir
                        .parent()
                        .context("invalid state path")?
                        .join("auth.json")
                } else {
                    self.dir.join("isolated-home/.codex/auth.json")
                };
                if crate::auth::session(&auth).is_some() {
                    ids.extend(
                        result
                            .iter()
                            .filter(|v| {
                                v["visibility"] != "hide"
                                    && current.native.contains(text(&v["slug"]))
                            })
                            .map(|v| text(&v["slug"]).to_string()),
                    );
                }
            }
            if doc["defaultModel"].is_string() && !ids.iter().any(|k| k == &doc["defaultModel"]) {
                doc["defaultModel"] = json!(ids.first());
            }
            doc["models"] = json!(ids);
            if name == "gemini-models.json" {
                doc["updatedAt"] = json!(chrono::Utc::now().to_rfc3339());
            }
            writes.push((name, doc))
        }
        let count = result.len();
        merged["models"] = Value::Array(result);
        if provider.is_some() {
            writes.push(("enabled-providers.json", enabled))
        }
        if model.is_some() {
            writes.push(("model-picker.json", picker))
        }
        writes.push(("merged-models.json", merged));
        commit(&self.dir, writes)?;
        Ok(json!({"ok":true,"models":count,"providers":ids.len()}))
    }
    pub fn publish(&self) -> Result<Value> {
        self.update(None, None)
    }
    pub fn set_provider(&self, id: &str, on: bool) -> Result<Value> {
        self.update(Some((id, on)), None)
    }
    pub fn set_model(&self, id: &str, on: bool) -> Result<Value> {
        self.update(None, Some((id, on)))
    }
}
fn commit(dir: &Path, writes: Vec<(&str, Value)>) -> Result<()> {
    let before = writes
        .iter()
        .map(|(name, _)| {
            let path = dir.join(name);
            if path.try_exists()? {
                Ok(Some(read(&path)?))
            } else {
                Ok(None)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    for (index, (name, value)) in writes.iter().enumerate() {
        if let Err(e) = atomic(dir, name, value) {
            for j in (0..index).rev() {
                let key = writes[j].0;
                if let Some(v) = &before[j] {
                    atomic(dir, key, v)?
                } else {
                    fs::remove_file(dir.join(key))?
                }
            }
            return Err(e);
        }
    }
    Ok(())
}

type Fingerprint = Vec<Option<(u64, std::time::SystemTime)>>;
fn fingerprint(dir: &Path) -> Fingerprint {
    [
        "merged-models.json",
        "native-aliases.json",
        "enabled-providers.json",
        "user-models.json",
        "caller-secret",
        "internal-secret",
    ]
    .iter()
    .map(|name| {
        let m = fs::metadata(dir.join(name)).ok()?;
        Some((m.len(), m.modified().ok()?))
    })
    .collect()
}
pub struct Store {
    pub dir: PathBuf,
    snapshot: std::sync::RwLock<(Fingerprint, std::sync::Arc<Catalog>)>,
}
impl Store {
    pub fn new(c: Catalog) -> Self {
        Self {
            dir: c.dir.clone(),
            snapshot: std::sync::RwLock::new((fingerprint(&c.dir), std::sync::Arc::new(c))),
        }
    }
    pub fn current(&self) -> Result<std::sync::Arc<Catalog>> {
        let stamp = fingerprint(&self.dir);
        {
            let cache = self.snapshot.read().unwrap();
            if cache.0 == stamp {
                return Ok(cache.1.clone());
            }
        }
        let mut cache = self.snapshot.write().unwrap();
        let stamp = fingerprint(&self.dir);
        if cache.0 != stamp {
            let c = Catalog::load(self.dir.clone())?;
            ensure!(
                fingerprint(&self.dir) == stamp,
                "catalog updated during read"
            );
            *cache = (stamp, std::sync::Arc::new(c));
        }
        Ok(cache.1.clone())
    }
}

impl Catalog {
    pub fn supports_images(&self, slug: &str) -> bool {
        self.image_models.contains(slug)
            || self
                .models
                .get(slug)
                .is_some_and(|m| m.input_modalities.iter().any(|s| s == "image"))
    }
    pub fn register(&self, provider: &str, id: &str, window: u64, images: bool) -> Result<Value> {
        let p = self.providers.get(provider).context("unknown provider")?;
        ensure!(
            p.auth_mode != "anonymous"
                && p.auth_mode != "per-model"
                && self.enabled.contains(self.family(provider)),
            "provider is unavailable"
        );
        ensure!(
            !retired(id)
                && !id.is_empty()
                && id.len() <= 256
                && !id.contains("..")
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b)),
            "invalid model id"
        );
        ensure!(
            (1024..=100_000_000).contains(&window),
            "invalid context window"
        );
        let slug = format!("{provider}/{id}");
        if let Some(m) = self
            .models
            .values()
            .find(|m| m.provider == provider && m.upstream_model == id)
        {
            return self.set_model(&m.slug, true);
        }
        let lock = private_file(&self.dir.join(".catalog.lock"), false)?;
        lock.lock()?;
        let path = self.dir.join("user-models.json");
        let mut user = load_or(&path, json!({"version":1,"models":[]}))?;
        ensure!(user["version"] == 1, "invalid user model file");
        let models = user["models"]
            .as_array_mut()
            .context("invalid user models")?;
        ensure!(
            !models.iter().any(|m| m["slug"] == slug) && !self.models.contains_key(&slug),
            "duplicate model"
        );
        let gateway = slug.replace(['/', ':', '.'], "-").to_ascii_lowercase();
        ensure!(
            !models.iter().any(|m| m["gatewayModel"] == gateway),
            "duplicate gateway"
        );
        models.push(json!({"provider":provider,"upstreamModel":id,"slug":slug,"gatewayModel":gateway,"listed":true,"displayName":id,"description":format!("{id} ({})",p.display_name),"priority":100,"contextWindow":window,"autoCompact":window*9/10,"inputModalities":if images{vec!["text","image"]}else{vec!["text"]},"defaultEffort":"high","reasoningLevels":[{"effort":"high","description":"High"}],"multiAgentVersion":"v1","compHash":format!("{gateway}-user-v1")}));
        atomic(&self.dir, "user-models.json", &user)?;
        drop(lock);
        self.set_model(&slug, true)
    }
}

impl Catalog {
    pub async fn discover(&self, provider: &str, mock: Option<&str>) -> Result<Value> {
        let p = self.providers.get(provider).context("unknown provider")?;
        if provider == crate::devin::ID {
            ensure!(self.enabled.contains(provider), "disabled provider");
            let client = crate::local::client()?;
            let session = crate::oauth::resolve(&self.dir, provider, &client, None).await?;
            let base = if cfg!(test) {
                mock.context("mock required")?
            } else {
                crate::devin::BASE
            };
            return crate::devin::discover(&client, base, &session.token).await;
        }
        ensure!(
            p.kind == "openai-compatible"
                && p.auth_mode != "per-model"
                && self.enabled.contains(self.family(provider)),
            "provider not enabled"
        );
        let url = if cfg!(test) {
            mock.context("mock endpoint required")?
        } else {
            p.base_url.trim_end_matches('/')
        };
        let base = reqwest::Url::parse(url)?;
        ensure!(
            base.scheme() == "https" || base.host_str() == Some("127.0.0.1"),
            "unsafe models endpoint"
        );
        let mut request = crate::local::client()?.get(format!("{url}/models"));
        if !p.keyless && p.auth_mode != "anonymous" {
            let vault = keys::host(&self.dir).then_some(&keys::System as &dyn keys::Vault);
            let key = p
                .credential
                .as_ref()
                .and_then(|c| c.resolve(&self.dir, vault))
                .context("provider credential missing")?;
            request = if p.id == "anthropic-api" {
                request
                    .header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01")
            } else {
                request.bearer_auth(key)
            }
        }
        let v = crate::local::bounded(request.send().await?, 16 * 1024 * 1024).await?;
        let list = v
            .get("data")
            .unwrap_or(&v)
            .as_array()
            .context("expected a model list")?;
        let mut entries = BTreeMap::new();
        for m in list {
            let id = m["id"]
                .as_str()
                .or_else(|| m["model"].as_str())
                .unwrap_or_default()
                .trim();
            if id.is_empty() || retired(id) || id.len() > 256 || id.chars().any(char::is_control) {
                continue;
            }
            let registered = self
                .models
                .values()
                .any(|e| e.provider == provider && e.upstream_model == id);
            if p.auth_mode == "anonymous" && !registered {
                continue;
            }
            let window = m["context_length"]
                .as_u64()
                .or_else(|| m["context_window"].as_u64());
            let images = m["vision"] == true
                || m["architecture"]["input_modalities"]
                    .as_array()
                    .is_some_and(|x| x.iter().any(|s| s == "image"));
            entries.insert(
                id,
                json!({"id":id,"registered":registered,"context":window,"images":images}),
            );
        }
        Ok(json!({"provider":provider,"models":entries.into_values().collect::<Vec<_>>()}))
    }
    pub async fn add_discovered(&self, provider: &str, id: &str) -> Result<Value> {
        let list = self.discover(provider, None).await?;
        let m = list["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .context("model not advertised by provider")?;
        self.register(
            provider,
            id,
            m["context"].as_u64().unwrap_or(131072),
            m["images"] == true,
        )
    }
}
