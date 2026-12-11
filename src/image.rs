use crate::{
    Result, pack,
    registry::Reference,
    store::{COMPONENT, CONFIG, Descriptor, LAYER, MANIFEST, Store, hex},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};
use toml_edit::{DocumentMut, Item};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub schema_version: u8,
    pub media_type: String,
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}
impl Manifest {
    pub fn read(bytes: &[u8]) -> Result<Self> {
        let m: Self = serde_json::from_slice(bytes)?;
        if m.schema_version != 2 || m.media_type != MANIFEST || m.config.media_type != CONFIG {
            return Err("expected a single-platform OCI image manifest and OCI config".into());
        }
        hex(&m.config.digest)?;
        for d in &m.layers {
            hex(&d.digest)?;
            if d.media_type != LAYER && d.media_type != "application/vnd.oci.image.layer.v1.tar" {
                return Err(format!("unsupported layer type {}", d.media_type).into());
            }
        }
        Ok(m)
    }
    pub fn children(&self) -> impl Iterator<Item = &Descriptor> {
        self.layers.iter().chain([&self.config])
    }
}

struct Component {
    name: String,
    source: PathBuf,
    dest: String,
}
struct Spec {
    base: Reference,
    command: Vec<String>,
    components: Vec<Component>,
}

fn string(item: Option<&Item>, field: &str) -> Result<String> {
    Ok(item
        .and_then(Item::as_str)
        .ok_or_else(|| format!("missing or invalid {field}"))?
        .to_owned())
}

impl Spec {
    fn read(path: &Path) -> Result<Self> {
        let parent = path.canonicalize()?.parent().unwrap().to_owned();
        let doc: DocumentMut = fs::read_to_string(path)?.parse()?;
        if string(doc.get("platform"), "platform")? != "linux/arm64" {
            return Err("supported platform is linux/arm64".into());
        }
        let mut base = string(doc.get("base"), "base")?;
        if let Some(layout) = base.strip_prefix("oci:") {
            let (dir, d) = layout
                .rsplit_once('@')
                .ok_or("base requires a pinned manifest digest")?;
            base = format!("oci:{}@{d}", parent.join(dir).display());
        }
        let base = Reference::parse(&base)?;
        hex(&base.selector).map_err(|_| "base requires a pinned manifest digest")?;
        let command: Vec<String> = doc
            .get("command")
            .and_then(Item::as_array)
            .ok_or("missing command array")?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or("invalid command argument")
            })
            .collect::<std::result::Result<_, _>>()?;
        if command.first().is_none_or(|s| s.is_empty()) {
            return Err("empty startup command".into());
        }
        let mut names = HashSet::new();
        let mut components: Vec<Component> = Vec::new();
        for c in doc
            .get("components")
            .and_then(Item::as_array_of_tables)
            .ok_or("expected [[components]]")?
        {
            let name = string(c.get("name"), "name")?;
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                || !names.insert(name.clone())
            {
                return Err(format!("invalid or duplicate component name {name}").into());
            }
            let dest = string(c.get("dest"), "dest")?;
            if components.iter().any(|c| {
                Path::new(&c.dest).starts_with(&dest) || Path::new(&dest).starts_with(&c.dest)
            }) {
                return Err("overlapping component destinations".into());
            }
            components.push(Component {
                name,
                source: parent.join(string(c.get("source"), "source")?),
                dest,
            });
        }
        Ok(Self {
            base,
            command,
            components,
        })
    }
}

pub fn build(store: &Store, spec_path: &Path) -> Result<String> {
    let spec = Spec::read(spec_path)?;
    let mut m = Manifest::read(&spec.base.manifest()?)?;
    for d in m.children() {
        spec.base.fetch(store, d)?;
    }
    let mut config = store.json(&m.config)?;
    if config["os"] != "linux"
        || config["architecture"] != "arm64"
        || config["rootfs"]["type"] != "layers"
    {
        return Err("base config must describe linux/arm64 and a layered rootfs".into());
    }
    let ids = config["rootfs"]["diff_ids"]
        .as_array()
        .ok_or("base lacks DiffIDs")?;
    if ids.len() != m.layers.len() {
        return Err("base layer and DiffID counts differ".into());
    }
    for id in ids {
        hex(id.as_str().ok_or("invalid DiffID")?)?;
    }
    // An inherited image is opaque runtime. Component labels belong to this release.
    for d in &mut m.layers {
        if let Some(a) = d
            .extra
            .get_mut("annotations")
            .and_then(Value::as_object_mut)
        {
            a.remove(COMPONENT);
        }
    }
    if !config["config"].is_null() && !config["config"].is_object() {
        return Err("base runtime config must be a JSON object".into());
    }
    config["config"]["Entrypoint"] = json!(spec.command);
    config["config"]["Cmd"] = json!([]);
    for c in spec.components {
        let (mut d, diff_id) = pack::pack(store, &c.source, &c.dest)?;
        d.extra
            .insert("annotations".into(), json!({(COMPONENT):c.name}));
        config["rootfs"]["diff_ids"]
            .as_array_mut()
            .unwrap()
            .push(json!(diff_id));
        if let Some(history) = config.get_mut("history") {
            history
                .as_array_mut()
                .ok_or("invalid base history")?
                .push(json!({"created_by":format!("modelpack {}",c.name)}));
        }
        m.layers.push(d);
    }
    m.config = store.put_bytes(&serde_json::to_vec(&config)?, CONFIG)?;
    let manifest = store.put_bytes(&serde_json::to_vec(&m)?, MANIFEST)?;
    let children: Vec<_> = m.children().cloned().collect();
    store.release_layout(&manifest, &children)?;
    Ok(manifest.digest)
}
