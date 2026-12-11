use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
pub const LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
pub const INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const COMPONENT: &str = "io.modelpack.component";
pub const TAG: &str = "org.opencontainers.image.ref.name";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: String,
    pub size: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

pub fn digest(reader: &mut impl Read) -> Result<String> {
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("sha256:{}", ::hex::encode(h.finalize())))
}

pub fn hex(d: &str) -> Result<&str> {
    d.strip_prefix("sha256:")
        .filter(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
        })
        .ok_or_else(|| format!("invalid SHA-256 digest: {d}").into())
}

pub fn blob(root: &Path, d: &str) -> Result<PathBuf> {
    Ok(root.join("blobs/sha256").join(hex(d)?))
}

pub fn verify(path: &Path, descriptor: &Descriptor) -> Result<()> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() != descriptor.size || digest(&mut file)? != descriptor.digest {
        return Err(format!("content mismatch for {}", descriptor.digest).into());
    }
    Ok(())
}

pub fn atomic(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or("missing output directory")?;
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(data)?;
    temp.persist(path)?;
    Ok(())
}

pub fn layout_index(descriptors: &[Descriptor]) -> Value {
    json!({"schemaVersion":2,"mediaType":INDEX,"manifests":descriptors})
}

pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(root.join("blobs/sha256"))?;
        Ok(Self {
            root: root.canonicalize()?,
        })
    }
    pub fn temp(&self) -> Result<NamedTempFile> {
        Ok(NamedTempFile::new_in(&self.root)?)
    }
    pub fn path(&self, d: &str) -> Result<PathBuf> {
        blob(&self.root, d)
    }

    pub fn put(&self, file: NamedTempFile, media: &str) -> Result<Descriptor> {
        let d = Descriptor {
            media_type: media.into(),
            digest: digest(&mut file.reopen()?)?,
            size: file.as_file().metadata()?.len(),
            extra: Map::new(),
        };
        file.persist(self.path(&d.digest)?)?;
        Ok(d)
    }
    pub fn put_bytes(&self, data: &[u8], media: &str) -> Result<Descriptor> {
        let mut f = self.temp()?;
        f.write_all(data)?;
        self.put(f, media)
    }
    pub fn json(&self, d: &Descriptor) -> Result<Value> {
        let p = self.path(&d.digest)?;
        verify(&p, d)?;
        Ok(serde_json::from_reader(File::open(p)?)?)
    }

    pub fn release_layout(&self, manifest: &Descriptor, children: &[Descriptor]) -> Result<()> {
        let dir = self.root.join("releases").join(hex(&manifest.digest)?);
        fs::create_dir_all(dir.join("blobs/sha256"))?;
        for d in children.iter().chain([manifest]) {
            match fs::hard_link(self.path(&d.digest)?, blob(&dir, &d.digest)?) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                result => result?,
            }
        }
        atomic(
            &dir.join("oci-layout"),
            br#"{"imageLayoutVersion":"1.0.0"}"#,
        )?;
        atomic(
            &dir.join("index.json"),
            &serde_json::to_vec(&layout_index(std::slice::from_ref(manifest)))?,
        )
    }
}
