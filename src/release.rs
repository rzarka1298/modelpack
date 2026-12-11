use crate::{
    Result,
    image::Manifest,
    registry::Reference,
    store::{COMPONENT, Descriptor, MANIFEST, Store, digest, hex},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
};

fn reviewed(store: &Store, id: &str) -> Result<(Manifest, Descriptor)> {
    if id.starts_with("oci:") {
        let image = Reference::parse(id)?;
        hex(&image.selector).map_err(|_| "an imported OCI release requires an immutable digest")?;
        let bytes = image.manifest()?;
        let manifest = Manifest::read(&bytes)?;
        for d in manifest.children() {
            image.fetch(store, d)?;
        }
        let descriptor = store.put_bytes(&bytes, MANIFEST)?;
        return Ok((manifest, descriptor));
    }
    let layout = store.root.join("releases").join(hex(id)?);
    let r = Reference::parse(&format!("oci:{}@{id}", layout.display()))?;
    let bytes = r.manifest()?;
    Ok((
        Manifest::read(&bytes)?,
        Descriptor {
            digest: id.into(),
            size: bytes.len() as u64,
            media_type: MANIFEST.into(),
            extra: Map::new(),
        },
    ))
}

fn names(m: &Manifest) -> Result<BTreeMap<String, &Descriptor>> {
    let mut map = BTreeMap::new();
    let mut runtime = 0;
    for d in &m.layers {
        let name = match d.extra.get("annotations").and_then(|a| a.get(COMPONENT)) {
            Some(v) => v.as_str().ok_or("invalid component name")?.to_owned(),
            None => {
                let name = format!("runtime[{runtime}]");
                runtime += 1;
                name
            }
        };
        if map.insert(name, d).is_some() {
            return Err("duplicate layer component".into());
        }
    }
    Ok(map)
}

pub fn plan(store: &Store, id: &str, baseline: &str, target: &str) -> Result<Value> {
    let (current, manifest) = reviewed(store, id)?;
    let bytes = if baseline.starts_with("sha256:") {
        reviewed(store, baseline)?;
        fs::read(store.path(baseline)?)?
    } else {
        Reference::parse(baseline)?.manifest()?
    };
    let old = Manifest::read(&bytes)?;
    let old_names = names(&old)?;
    let current_names = names(&current)?;
    let dest = Reference::target(target)?;
    let mut availability = HashMap::new();
    let mut missing = 0;
    let mut components = Vec::new();
    for (name, d) in &current_names {
        let present = if let Some(&present) = availability.get(&d.digest) {
            present
        } else {
            let present = dest.has(d)?;
            availability.insert(d.digest.clone(), present);
            if !present {
                missing += d.size;
            }
            present
        };
        let prev = old_names.get(name);
        let status = match prev {
            None => "added",
            Some(p) if p.digest == d.digest => "unchanged",
            Some(_) => "changed",
        };
        components.push(json!({"name":name,"status":status,"previous_digest":prev.map(|d| &d.digest),"digest":d.digest,"compressed_bytes":d.size,"present":present}));
    }
    for (name, d) in &old_names {
        if !current_names.contains_key(name) {
            components.push(json!({"name":name,"status":"removed","previous_digest":d.digest,"digest":null,"compressed_bytes":0,"present":null}));
        }
    }
    let config_bytes = if dest.has(&current.config)? {
        0
    } else {
        current.config.size
    };
    Ok(
        json!({"release":manifest.digest,"baseline":digest(&mut &bytes[..])?,"destination":target,"components":components,
        "missing_layer_bytes":missing,"missing_config_bytes":config_bytes,"manifest_bytes":manifest.size}),
    )
}

pub fn push(store: &Store, id: &str, target: &str) -> Result<Value> {
    let (m, manifest) = reviewed(store, id)?;
    let dest = Reference::target(target)?;
    let mut sent = HashSet::new();
    let mut layers = 0;
    let mut config = 0;
    for d in m.children() {
        if sent.insert(&d.digest) && !dest.has(d)? {
            dest.upload(d, &store.path(&d.digest)?)?;
            if d.media_type == crate::store::CONFIG {
                config += d.size;
            } else {
                layers += d.size;
            }
        }
    }
    dest.publish(&manifest, &store.path(&manifest.digest)?)?;
    Ok(
        json!({"release":manifest.digest,"destination":target,"uploaded_layer_bytes":layers,"uploaded_config_bytes":config,"manifest_bytes":manifest.size}),
    )
}
