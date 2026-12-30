//! Scenario files: a folder with `scenario.json`, node programs and an optional
//! `check.js` that inspects every node's published state for broken promises.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeSpec {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub program: String,
    #[serde(default)]
    pub config: Value,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct LinkProps {
    pub latency_ms: f64,
    pub jitter_ms: f64,
    /// Probabilities, 0 to 1.
    pub loss: f64,
    pub duplicate: f64,
    /// 0 means unlimited.
    pub bandwidth_kbps: f64,
    /// Bytes that may wait for a busy link before new packets are dropped.
    pub queue_bytes: u32,
    pub mtu: u32,
}

impl Default for LinkProps {
    fn default() -> Self {
        LinkProps {
            latency_ms: 20.0,
            jitter_ms: 4.0,
            loss: 0.0,
            duplicate: 0.0,
            bandwidth_kbps: 0.0,
            queue_bytes: 32_000,
            mtu: 1500,
        }
    }
}

impl LinkProps {
    pub fn clamped(self) -> Self {
        let f = |v: f64, lo: f64, hi: f64| if v.is_finite() { v.clamp(lo, hi) } else { lo };
        LinkProps {
            latency_ms: f(self.latency_ms, 0.001, 60_000.0),
            jitter_ms: f(self.jitter_ms, 0.0, 60_000.0),
            loss: f(self.loss, 0.0, 1.0),
            duplicate: f(self.duplicate, 0.0, 1.0),
            bandwidth_kbps: f(self.bandwidth_kbps, 0.0, 1e9),
            queue_bytes: self.queue_bytes,
            mtu: self.mtu.max(68),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LinkSpec {
    pub between: [String; 2],
    #[serde(flatten)]
    pub props: Option<serde_json::Map<String, Value>>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FaultKind {
    Crash,
    Cut,
    Partition,
    Loss,
    Latency,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Scenario {
    #[serde(default)]
    pub name: String,
    pub title: String,
    pub about: String,
    #[serde(default = "default_horizon")]
    pub horizon_ms: u64,
    pub nodes: Vec<NodeSpec>,
    pub links: Vec<LinkSpec>,
    /// Applied to every link before its own settings.
    #[serde(default)]
    pub link_defaults: LinkProps,
    /// Which faults a hunt may inject.
    #[serde(default)]
    pub faults: Vec<FaultKind>,
    /// Program path to source. Filled in by the loader.
    #[serde(default)]
    pub programs: BTreeMap<String, String>,
    #[serde(default)]
    pub check: Option<String>,
}

fn default_horizon() -> u64 {
    10_000
}

/// Plain folder names only: names also arrive from the browser.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl Scenario {
    pub fn load(root: &Path, name: &str) -> Result<Scenario> {
        if !valid_name(name) {
            bail!("\"{name}\" is not a valid scenario name");
        }
        let dir = root.join(name);
        let read = |p: &str| {
            let path = dir.join(p);
            std::fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))
        };
        let mut s: Scenario = serde_json::from_str(&read("scenario.json")?)
            .with_context(|| format!("{name}/scenario.json is not a valid scenario"))?;
        s.name = name.to_string();
        for node in &s.nodes {
            if !s.programs.contains_key(&node.program) {
                let src = read(&node.program)?;
                s.programs.insert(node.program.clone(), src);
            }
        }
        if let Some(path) = &s.check {
            s.check = Some(read(path)?);
        }
        s.validate()?;
        Ok(s)
    }

    pub fn validate(&self) -> Result<()> {
        let mut ids = BTreeSet::new();
        for n in &self.nodes {
            if !valid_name(&n.id) {
                bail!("node id \"{}\" may only use letters, digits, - and _", n.id);
            }
            if !ids.insert(&n.id) {
                bail!("two nodes are called \"{}\"", n.id);
            }
        }
        if self.nodes.len() > 200 {
            bail!("a scenario can have at most 200 nodes");
        }
        let mut seen = BTreeSet::new();
        for l in &self.links {
            let [a, b] = &l.between;
            if !ids.contains(a) || !ids.contains(b) || a == b {
                bail!("link {a} to {b} must join two different, existing nodes");
            }
            if !seen.insert(if a < b { (a, b) } else { (b, a) }) {
                bail!("{a} and {b} are linked twice");
            }
            self.props(l)?;
        }
        Ok(())
    }

    pub fn props(&self, link: &LinkSpec) -> Result<LinkProps> {
        merge_props(self.link_defaults, link.props.as_ref())
    }

    pub fn list(root: &Path) -> Result<Vec<(String, String)>> {
        let mut out = vec![];
        for entry in std::fs::read_dir(root).with_context(|| format!("no scenarios at {}", root.display()))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if let Ok(s) = Scenario::load(root, &name) {
                out.push((name, s.title));
            }
        }
        out.sort();
        Ok(out)
    }
}

pub fn merge_props(base: LinkProps, over: Option<&serde_json::Map<String, Value>>) -> Result<LinkProps> {
    let mut v = serde_json::to_value(base)?;
    if let Some(over) = over {
        for (k, x) in over {
            v[k] = x.clone();
        }
    }
    Ok(serde_json::from_value::<LinkProps>(v).context("bad link settings")?.clamped())
}
