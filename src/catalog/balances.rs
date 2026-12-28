use super::*;
use futures_util::{StreamExt, stream};

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}
fn display(id: &str, v: &Value) -> Option<String> {
    let usd = |amount: f64| format!("USD {amount:.2}");
    let data = &v["data"];
    Some(match id {
        "deepseek" => {
            let entries = v["balance_infos"].as_array()?;
            let a = entries
                .iter()
                .find(|r| r["currency"] == "USD")
                .or_else(|| entries.first())?;
            format!(
                "{} {:.2}",
                a["currency"].as_str()?,
                number(&a["total_balance"])?
            )
        }
        "kimi-api" => usd(number(&data["available_balance"])?),
        "kimi-api-cn" => format!("CNY {:.2}", number(&data["available_balance"])?),
        "openrouter" => {
            if let (Some(b), Some(spent)) =
                (number(&data["total_credits"]), number(&data["total_usage"]))
            {
                usd(b - spent)
            } else if let Some(remaining) = number(&data["limit_remaining"]) {
                format!("Limite chiave · {}", usd(remaining))
            } else {
                format!("Spesi · {}", usd(number(&data["usage"])?))
            }
        }
        "refuseless" => format!("Crediti pagati · {}", usd(number(&v["available"])?)),
        "commandcode" => {
            let c = &v["credits"];
            usd(number(&c["monthlyCredits"])?
                + number(&c["purchasedCredits"]).unwrap_or(0.)
                + number(&c["freeCredits"]).unwrap_or(0.))
        }
        "opencode-go" => [
            ("rolling", "Periodo corrente"),
            ("weekly", "Settimana"),
            ("monthly", "Mese"),
        ]
        .into_iter()
        .find_map(|(k, label)| {
            let n = number(&v["usage"][k]["percent"])?;
            (0.0..=100.)
                .contains(&n)
                .then(|| format!("{label} · {:.0}% residuo", 100. - n))
        })?,
        _ => return None,
    })
}
const APIS: [(&str, &str); 7] = [
    ("deepseek", "https://api.deepseek.com/user/balance"),
    ("kimi-api", "https://api.moonshot.ai/v1/users/me/balance"),
    ("kimi-api-cn", "https://api.moonshot.cn/v1/users/me/balance"),
    ("openrouter", "https://openrouter.ai/api/v1/credits"),
    ("refuseless", "https://api.refuseless.com/v1/credits"),
    (
        "commandcode",
        "https://api.commandcode.ai/alpha/billing/credits",
    ),
    ("opencode-go", "https://opencode.ai/zen/go/v1/usage"),
];
impl Catalog {
    pub async fn balances(&self) -> Result<Value> {
        ensure!(
            keys::host(&self.dir) && keys::discovery(&self.dir),
            "requires a connected profile"
        );
        let client = crate::local::client()?;
        let items = stream::iter(APIS)
            .filter(|(id, _)| std::future::ready(self.enabled.contains(*id)))
            .map(|(id, url)| {
                let client = &client;
                async move {
                    let p = self.providers.get(id)?;
                    if reqwest::Url::parse(&p.base_url).ok()?.origin()
                        != reqwest::Url::parse(url).ok()?.origin()
                    {
                        return None;
                    }
                    let key = p
                        .credential
                        .as_ref()?
                        .resolve(&self.dir, Some(&keys::System))?;
                    let get = |url: &str| {
                        client
                            .get(url)
                            .bearer_auth(&key)
                            .timeout(std::time::Duration::from_secs(8))
                            .send()
                    };
                    let mut reply = get(url).await.ok()?;
                    if id == "openrouter" && !reply.status().is_success() {
                        reply = get("https://openrouter.ai/api/v1/key").await.ok()?
                    }
                    let value = crate::local::bounded(reply, 512 * 1024).await.ok()?;
                    Some((id.to_string(), json!(display(id, &value)?)))
                }
            })
            .buffer_unordered(3)
            .filter_map(std::future::ready)
            .collect::<serde_json::Map<String, Value>>()
            .await;
        Ok(Value::Object(items))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reported_amounts_only() {
        assert_eq!(
            display(
                "openrouter",
                &json!({"data":{"total_credits":10,"total_usage":1.25}})
            )
            .unwrap(),
            "USD 8.75"
        );
        assert_eq!(
            display(
                "deepseek",
                &json!({"balance_infos":[{"currency":"CNY","total_balance":"2.66"}]})
            )
            .unwrap(),
            "CNY 2.66"
        );
        assert_eq!(
            display("opencode-go", &json!({"usage":{"weekly":{"percent":37}}})).unwrap(),
            "Settimana · 63% residuo"
        );
        assert_eq!(
            display(
                "commandcode",
                &json!({"credits":{"monthlyCredits":0,"freeCredits":3}})
            )
            .unwrap(),
            "USD 3.00"
        );
        assert!(display("unknown", &json!({})).is_none());
    }
}
