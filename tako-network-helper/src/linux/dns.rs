use super::{Result, config::interface, host::Host, require};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const RESOLVED: &str = "systemd-resolved.service";
type Values = BTreeMap<String, Vec<String>>;
#[derive(Serialize, Deserialize, Clone)]
pub struct DnsSettings {
    original: Values,
    installed: Values,
}

impl Host<'_> {
    fn dns_values(&self, dev: &str, setting: &str) -> Result<Vec<String>> {
        let output = self.runner.run(&["resolvectl", setting, dev])?;
        let bad = "unsupported per-link resolved response";
        let (heading, value) = output.trim().split_once(':').ok_or(bad)?;
        let index = heading
            .strip_prefix("Link ")
            .and_then(|s| s.strip_suffix(&format!(" ({dev})")))
            .ok_or(bad)?;
        require(index.parse::<u32>().is_ok(), bad)?;
        let values: Vec<_> = value.split_whitespace().map(str::to_owned).collect();
        require(
            values.len() <= 32
                && values.iter().all(|v| {
                    v.len() <= 255
                        && !v.starts_with('-')
                        && v.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b":.%#_[]~+-".contains(&b))
                }),
            bad,
        )?;
        if setting == "default-route" {
            require(values == ["yes"] || values == ["no"], bad)?;
        }
        Ok(values)
    }

    fn set_dns(&self, dev: &str, setting: &str, values: &[String]) -> Result<()> {
        let mut args = vec!["resolvectl", setting, dev];
        if values.is_empty() {
            args.push("");
        } else {
            args.extend(values.iter().map(String::as_str));
        }
        self.runner.run(&args)?;
        Ok(())
    }

    pub fn restore_dns(&self, id: &str) -> Result<()> {
        let Some(record) = &self.state.networks[id].dns_settings else {
            return Ok(());
        };
        if !self.runner.available("resolvectl") || !self.runner.active(RESOLVED)? {
            return Ok(());
        }
        let dev = interface(id);
        for (setting, installed) in &record.installed {
            if self.dns_values(&dev, setting)? == *installed {
                self.set_dns(
                    &dev,
                    setting,
                    record.original.get(setting).ok_or("missing DNS baseline")?,
                )?;
            }
        }
        Ok(())
    }

    // Split DNS can degrade independently of the peer and SSH acknowledgement.
    pub fn configure_dns(&mut self, id: &str) -> Value {
        let mut mutating = false;
        let result = (|| -> Result<()> {
            require(
                self.runner.available("resolvectl"),
                "native service DNS requires systemd-resolved; resolver configuration was not changed",
            )?;
            require(
                self.runner.active(RESOLVED)?,
                "native service DNS requires active systemd-resolved",
            )?;
            let dev = interface(id);
            let network = self.state.networks.get_mut(id).unwrap();
            let installed = Values::from([
                ("dns".into(), vec![network.config.address.0.to_string()]),
                ("domain".into(), vec!["~tako".into()]),
                ("default-route".into(), vec!["no".into()]),
            ]);
            let previous = network.dns_settings.clone();
            let mut original = Values::new();
            for setting in installed.keys() {
                let current = self.dns_values(&dev, setting)?;
                if let Some(old) = &previous {
                    let baseline = if setting == "default-route" {
                        current == ["yes"]
                    } else {
                        current.is_empty()
                    };
                    require(
                        baseline
                            || old.original.get(setting) == Some(&current)
                            || old.installed.get(setting) == Some(&current),
                        "per-link DNS settings changed outside Tako",
                    )?;
                }
                original.insert(setting.clone(), current);
            }
            if let Some(old) = previous {
                original = old.original;
            }
            self.state.networks.get_mut(id).unwrap().dns_settings = Some(DnsSettings {
                original,
                installed: installed.clone(),
            });
            self.save()?;
            mutating = true;
            for setting in ["dns", "domain", "default-route"] {
                self.set_dns(&dev, setting, &installed[setting])?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => json!({"dns_supported":true}),
            Err(mut e) => {
                if mutating && self.restore_dns(id).is_err() {
                    e.0.push_str("; per-link DNS rollback is incomplete");
                }
                json!({"dns_supported":false,"dns_error":e.0})
            }
        }
    }
}
