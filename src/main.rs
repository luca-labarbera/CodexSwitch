mod accounts;
mod antigravity;
mod auth;
mod bridge;
mod cache;
mod catalog;
mod checkpoint;
mod commandcode;
#[cfg(target_os = "macos")]
mod control;
mod devin;
mod failover;
mod gemini;
#[cfg(target_os = "macos")]
mod icons;
mod image_replay;
#[cfg(target_os = "macos")]
mod indicator;
mod local;
#[cfg(target_os = "macos")]
mod macos;
mod meter;
mod oauth;
#[cfg(target_os = "macos")]
mod panel;
mod pool;
mod quota;
mod replay;
mod server;
mod service;
mod settings;
mod setup;
mod stream;
mod transport;
#[cfg(target_os = "macos")]
mod tray_usage;
#[cfg(target_os = "macos")]
mod webpanel;
use std::{path::PathBuf, sync::Arc};
fn main() -> anyhow::Result<()> {
    let path = std::env::var_os("CODEX_SWITCH_STATE")
        .or_else(|| std::env::var_os("BETTER_CODEX_STATE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap()).join(".codex/codex-router")
        });

    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_else(|| {
        if std::env::current_exe()
            .ok()
            .is_some_and(|p| p.ends_with("Contents/MacOS/CodexSwitch"))
        {
            "app".into()
        } else if std::env::current_exe()
            .ok()
            .is_some_and(|p| p.ends_with("Contents/MacOS/CodexSwitchPreview"))
        {
            "preview".into()
        } else {
            "check".into()
        }
    });
    if matches!(cmd.as_str(), "help" | "-h" | "--help") {
        println!("{}", include_str!("../commands.txt"));
        return Ok(());
    }
    if cmd == "replay-stats" {
        // Offline only. Do not initialize the service, load an account, or print payloads.
        use std::io::Read;
        let mut buf = Vec::new();
        std::io::stdin()
            .take(256 * 1024 * 1024 + 1)
            .read_to_end(&mut buf)?;
        anyhow::ensure!(buf.len() <= 256 * 1024 * 1024, "request too large");
        let bytes = bytes::Bytes::from(buf);
        let (small, stats) = image_replay::reduce(bytes.clone())?;
        let size = |data: bytes::Bytes| async move {
            transport::native_body(vec![data])
                .await
                .0
                .iter()
                .map(bytes::Bytes::len)
                .sum::<usize>()
        };
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        let before = rt.block_on(size(bytes));
        let after = rt.block_on(size(small));
        println!(
            "{}",
            serde_json::json!({"before":before,"after":after,"omittedImages":stats.count,"imageBytesSaved":stats.saved})
        );
        return Ok(());
    }
    if matches!(cmd.as_str(), "connect" | "app" | "background")
        && !path.join("caller-secret").exists()
    {
        catalog::Catalog::init(&path)?;
    }
    if cmd == "init" {
        catalog::Catalog::init(&path)?;
        return Ok(());
    }
    let cat = catalog::Catalog::load(path)?;
    match cmd.as_str() {
        "connect" | "disconnect" => {
            setup::connect(&cat, cmd == "connect")?;
            println!("Configuration saved. Restart Codex to apply it.");
        }
        "providers" | "picker" => {
            let value = if let Some(id) = args.next() {
                let on = match args.next().as_deref() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => anyhow::bail!("expected on or off"),
                };
                anyhow::ensure!(args.next().is_none(), "unexpected argument");
                if cmd == "providers" {
                    cat.set_provider(&id, on)?
                } else {
                    cat.set_model(&id, on)?
                }
            } else if cmd == "providers" {
                serde_json::json!(cat.providers())
            } else {
                serde_json::json!(cat.inventory())
            };
            println!("{value}");
        }
        "publish" => println!("{}", cat.publish()?),
        "keychain" => {
            let id = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("provider required"))?;
            let action = args.next().unwrap_or_else(|| "status".into());
            anyhow::ensure!(args.next().is_none(), "unexpected argument");
            println!("{}", cat.keychain(&id, &action)?);
        }
        "settings" => {
            if let Some(key) = args.next() {
                let id = settings::OptionId::parse(&key)?;
                let on = match args.next().as_deref() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => anyhow::bail!("expected on or off"),
                };
                anyhow::ensure!(args.next().is_none(), "unexpected settings argument");
                id.set(&cat.dir, on)?;
            }
            println!("{}", settings::snapshot(&cat.dir));
        }
        "local" => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            println!("{}", runtime.block_on(local::cli(&cat, args))?);
        }
        "vision" => println!(
            "{}",
            local::vision_setting(&cat, &args.next().unwrap_or_else(|| "status".into()))?
        ),
        "oauth" => {
            let provider = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("provider required"))?;
            let op = args.next().unwrap_or_else(|| "status".into());
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            println!("{}", rt.block_on(oauth::command(&cat.dir, &provider, &op))?);
        }
        "accounts" => {
            let op = args.next().unwrap_or_else(|| "list".into());
            let id = args.next().unwrap_or_default();
            if op == "remove" {
                anyhow::ensure!(
                    args.next().as_deref() == Some("--yes"),
                    "remove requires --yes"
                )
            }
            anyhow::ensure!(args.next().is_none(), "unexpected argument");
            let result = match op.as_str() {
                "list" => accounts::snapshot(&cat.dir)?,
                "login" => {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    runtime.block_on(accounts::login(&cat.dir, &id))?;
                    accounts::snapshot(&cat.dir)?
                }
                _ => accounts::change(&cat.dir, &op, &id)?,
            };
            println!("{result}");
        }
        "service" => {
            let op = args.next().unwrap_or_else(|| "status".into());
            let port = args
                .next()
                .unwrap_or_else(|| {
                    if std::env::current_exe()
                        .ok()
                        .is_some_and(|p| p.ends_with("Contents/MacOS/CodexSwitch"))
                    {
                        "4202".into()
                    } else {
                        "14202".into()
                    }
                })
                .parse()?;
            println!("{}", service::command(&cat.dir, &op, port)?);
        }
        "discover" | "add" => {
            let provider = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("expected provider"))?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = if cmd == "discover" {
                rt.block_on(cat.discover(&provider, None))?
            } else {
                let model = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("expected model id"))?;
                rt.block_on(cat.add_discovered(&provider, &model))?
            };
            println!("{result}");
        }
        "stats" => println!(
            "{}",
            meter::summary(&cat.dir, args.next().unwrap_or_else(|| "1".into()).parse()?)?
        ),
        "discovery" => {
            if let Some(action) = args.next() {
                anyhow::ensure!(
                    matches!(action.as_str(), "on" | "off") && args.next().is_none(),
                    "expected on or off"
                );
                settings::atomic(
                    &cat.dir,
                    "discovery-mode.json",
                    &serde_json::json!({"version":1,"discovery":if action=="on"{"enabled"}else{"disabled"}}),
                )?;
            }
            println!(
                "{}",
                serde_json::json!({"enabled":catalog::keys::discovery(&cat.dir)})
            )
        }
        "balances" => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            println!("{}", rt.block_on(cat.balances())?);
        }
        "check" => println!("{}", cat.report()),
        "models" => println!("{}", serde_json::to_string(&cat.listed)?),
        "usage" => println!(
            "{}",
            serde_json::to_string(&meter::recent(&cat.dir.join("usage-events.jsonl")))?
        ),
        #[cfg(target_os = "macos")]
        "preview" => macos::run(Arc::new(server::App::new(cat)?), true, true, None),
        "serve" | "app" | "background" => {
            let port = args
                .next()
                .unwrap_or_else(|| {
                    if std::env::current_exe()
                        .ok()
                        .is_some_and(|p| p.ends_with("Contents/MacOS/CodexSwitch"))
                    {
                        "4202".into()
                    } else {
                        "14202".into()
                    }
                })
                .parse::<u16>()?;
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            let app = Arc::new(server::App::new(cat)?);
            let listener = rt.block_on(tokio::net::TcpListener::bind((
                std::net::Ipv4Addr::LOCALHOST,
                port,
            )))?;
            println!("Codex Switch • {}", listener.local_addr()?);
            let router = app.clone().router();
            let task = rt.spawn(async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(async {
                        let _ = tokio::signal::ctrl_c().await;
                    })
                    .await
            });
            #[cfg(target_os = "macos")]
            if cmd == "app" || cmd == "background" {
                macos::run(app, false, cmd == "app", Some(rt.handle().clone()));
                return Ok(());
            }
            rt.block_on(task)??;
        }
        _ => anyhow::bail!("unknown command, use codex-switch --help"),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
