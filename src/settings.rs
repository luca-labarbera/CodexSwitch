//! Settings are shared with older installations. Never rewrite a corrupt
//! document, discard unknown fields, or enable session sharing implicitly.
use crate::catalog::read;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
#[derive(Clone, Copy)]
pub enum OptionId {
    External,
    Native,
    Failover,
}
pub const OPTIONS: [(OptionId, &str, &str); 3] = [
    (
        OptionId::External,
        "Conversazioni con altri provider",
        "Accorcia i risultati più lunghi degli strumenti dopo averli usati.",
    ),
    (
        OptionId::Native,
        "Conversazioni con ChatGPT",
        "Accorcia i risultati meno recenti anche nelle chat con ChatGPT.",
    ),
    (
        OptionId::Failover,
        "Cambio automatico del modello",
        "Se la quota finisce, la richiesta può passare a un altro provider abilitato, anche a pagamento.",
    ),
];
impl OptionId {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "external" => Ok(Self::External),
            "native" => Ok(Self::Native),
            "failover" => Ok(Self::Failover),
            _ => anyhow::bail!("unknown setting"),
        }
    }
    fn file(self) -> &'static str {
        match self {
            Self::Failover => "failover.json",
            _ => "tool-result-aging.json",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::Native => "nativeEnabled",
            _ => "enabled",
        }
    }
    fn document(self, dir: &Path) -> Result<Value> {
        let path = dir.join(self.file());
        if !path.try_exists()? {
            return Ok(match self {
                Self::Failover => json!({"version":1,"enabled":true,"chain":[]}),
                _ => {
                    json!({"version":1,"enabled":false,"nativeEnabled":false,"retentionTtlDays":7})
                }
            });
        }
        let v = read(&path)?;
        ensure!(
            v["version"] == 1 && v["enabled"].is_boolean(),
            "unsupported settings format"
        );
        Ok(v)
    }
    pub fn enabled(self, dir: &Path) -> bool {
        if !matches!(self, Self::Failover)
            && std::env::var("CODEX_ROUTER_TOOL_RESULT_AGING").as_deref() == Ok("0")
        {
            return false;
        }
        self.document(dir).is_ok_and(|d| d[self.key()] == true)
    }
    pub fn set(self, dir: &Path, on: bool) -> Result<()> {
        let lock = private_file(&dir.join(".codex-switch-settings.lock"), false)?;
        lock.lock()?;
        let mut v = self.document(dir)?;
        v[self.key()] = json!(on);
        atomic(dir, self.file(), &v)
    }
}
pub(crate) fn private_file(path: &Path, exclusive: bool) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true)
        .read(true)
        .create(true)
        .create_new(exclusive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    Ok(opts.open(path)?)
}
pub fn atomic(dir: &Path, name: &str, v: &Value) -> Result<()> {
    let tmp = dir.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let mut f = private_file(&tmp, true)?;
    let result = (|| -> Result<()> {
        serde_json::to_writer_pretty(&mut f, v)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, dir.join(name))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}
pub fn snapshot(dir: &Path) -> Value {
    json!({"external":OptionId::External.enabled(dir),"native":OptionId::Native.enabled(dir),"failover":OptionId::Failover.enabled(dir)})
}
