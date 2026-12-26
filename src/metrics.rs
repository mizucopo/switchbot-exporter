use std::{array, collections::HashMap};

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use crate::switchbot::Device;

const FAMILIES: &[(&str, &str, &str)] = &[
    ("battery", "battery", "Battery level"),
    ("humidity", "humidity", "Humidity"),
    ("temperature", "temperature", "Temperature"),
    ("CO2", "co2", "CO2"),
    ("voltage", "voltage", "Voltage"),
    ("weight", "weight", "Weight"),
    ("electricCurrent", "electric_current", "ElectricCurrent"),
];

pub struct Metrics {
    names: HashMap<String, String>,
    samples: [Vec<(String, String)>; FAMILIES.len()],
    scrape_counts: Option<(usize, usize)>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            names: HashMap::new(),
            samples: array::from_fn(|_| Vec::new()),
            scrape_counts: None,
        }
    }
}

impl Metrics {
    pub(crate) fn set_scrape_counts(&mut self, successful: usize, failed: usize) {
        self.scrape_counts = Some((successful, failed));
    }

    pub fn add(&mut self, device: &Device, status: &Map<String, Value>) -> Result<()> {
        // 端末の全項目を検証してから追加し、不正端末の一部だけを公開しない。
        for &(key, _, _) in FAMILIES {
            if let Some(value) = status.get(key)
                && !value.is_number()
            {
                bail!("SwitchBot metric {key} is not numeric");
            }
        }
        self.names
            .insert(device.device_id.clone(), device.device_name.clone());
        for (index, (key, _, _)) in FAMILIES.iter().enumerate() {
            if let Some(value) = status.get(*key) {
                let sample = (device.device_id.clone(), value.to_string());
                // 重複IDは最初の出現順序を保ち、値だけを更新する。
                if let Some(existing) = self.samples[index]
                    .iter_mut()
                    .find(|(id, _)| id == &device.device_id)
                {
                    *existing = sample;
                } else {
                    self.samples[index].push(sample);
                }
            }
        }
        Ok(())
    }

    pub fn render(&self) -> String {
        let mut lines = Vec::new();
        for (index, (_, suffix, help)) in FAMILIES.iter().enumerate() {
            let name = format!("switchbot_device_{suffix}");
            lines.push(format!("# HELP {name} SwitchBot {help}"));
            lines.push(format!("# TYPE {name} gauge"));
            for (id, value) in &self.samples[index] {
                lines.push(format!(
                    "{name}{{device_id=\"{}\",device_name=\"{}\"}} {value}",
                    escape_label(id),
                    escape_label(&self.names[id]),
                ));
            }
        }
        if let Some((successful, failed)) = self.scrape_counts {
            for (suffix, help, count) in [
                (
                    "target",
                    "Devices targeted by this scrape",
                    successful + failed,
                ),
                (
                    "successful",
                    "Devices with a valid status in this scrape",
                    successful,
                ),
                (
                    "failed",
                    "Devices missing a valid status in this scrape",
                    failed,
                ),
            ] {
                let name = format!("switchbot_scrape_devices_{suffix}");
                lines.push(format!("# HELP {name} {help}"));
                lines.push(format!("# TYPE {name} gauge"));
                lines.push(format!("{name} {count}"));
            }
        }
        lines.join("\n")
    }
}

pub fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"")
}
