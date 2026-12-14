use crate::{
    Result,
    store::{self, Descriptor, MANIFEST, Store, TAG, atomic, digest, hex, layout_index, verify},
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::NamedTempFile;
use url::Url;

enum Transport {
    Layout(PathBuf),
    Http(Url),
}
pub struct Reference {
    transport: Transport,
    pub selector: String,
}

fn valid_tag(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

impl Reference {
    pub fn parse(input: &str) -> Result<Self> {
        let local = input.starts_with("oci:");
        let reference = input.strip_prefix("oci:").unwrap_or(input);
        let (repository, selector) = if let Some((repo, d)) = reference.rsplit_once('@') {
            hex(d)?;
            (repo, d)
        } else {
            let (repo, tag) = reference
                .rsplit_once(':')
                .ok_or("explicit tag or digest required")?;
            if !valid_tag(tag) {
                return Err("invalid tag".into());
            }
            (repo, tag)
        };
        if repository.is_empty() {
            return Err("empty repository".into());
        }
        let transport = if local {
            Transport::Layout(repository.into())
        } else {
            let (host, repo) = repository
                .split_once('/')
                .ok_or("expected localhost:PORT/repository")?;
            let url = Url::parse(&format!("http://{host}/"))?;
            if !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err("only loopback registries are supported".into());
            }
            // A digest pins the content even when an image reference also carries a tag.
            let repo = if selector.starts_with("sha256:") {
                match repo.rsplit_once(':') {
                    Some((path, tag)) if valid_tag(tag) => path,
                    Some(_) => return Err("invalid tag in pinned image reference".into()),
                    None => repo,
                }
            } else {
                repo
            };
            if repo.split('/').any(|p| {
                p.is_empty()
                    || !p.as_bytes()[0].is_ascii_alphanumeric()
                    || !p.bytes().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c)
                    })
            }) {
                return Err("invalid repository path".into());
            }
            Transport::Http(url.join(&format!("v2/{repo}/"))?)
        };
        Ok(Self {
            transport,
            selector: selector.into(),
        })
    }

    pub fn target(input: &str) -> Result<Self> {
        let r = Self::parse(input)?;
        if !valid_tag(&r.selector) {
            return Err("destination requires a tag".into());
        }
        Ok(r)
    }

    pub fn manifest(&self) -> Result<Vec<u8>> {
        let bytes = match &self.transport {
            Transport::Layout(path) => {
                let d = if self.selector.starts_with("sha256:") {
                    self.selector.clone()
                } else {
                    let descs = read_index(path)?;
                    let desc = descs
                        .iter()
                        .find(|d| {
                            d.extra
                                .get("annotations")
                                .and_then(|a| a.get(TAG))
                                .and_then(Value::as_str)
                                == Some(&self.selector)
                        })
                        .ok_or("tag missing from OCI index")?;
                    desc.digest.clone()
                };
                let bytes = fs::read(store::blob(path, &d)?)?;
                if digest(&mut &bytes[..])? != d {
                    return Err("layout manifest digest mismatch".into());
                }
                bytes
            }
            Transport::Http(base) => {
                let r = request(
                    "GET",
                    &base.join(&format!("manifests/{}", self.selector))?,
                    None,
                    None,
                )?;
                r.expect(200)?;
                let bytes = fs::read(r.body.path())?;
                if let Some(d) = r.header("docker-content-digest")
                    && digest(&mut &bytes[..])? != d
                {
                    return Err("registry manifest digest mismatch".into());
                }
                bytes
            }
        };
        if self.selector.starts_with("sha256:") && digest(&mut &bytes[..])? != self.selector {
            return Err("pinned manifest digest mismatch".into());
        }
        Ok(bytes)
    }

    pub fn fetch(&self, store: &Store, d: &Descriptor) -> Result<()> {
        let path = store.path(&d.digest)?;
        if path.exists() && verify(&path, d).is_ok() {
            return Ok(());
        }
        let mut file = store.temp()?;
        match &self.transport {
            Transport::Layout(root) => {
                io::copy(&mut File::open(store::blob(root, &d.digest)?)?, &mut file)?;
            }
            Transport::Http(base) => {
                let r = request(
                    "GET",
                    &base.join(&format!("blobs/{}", d.digest))?,
                    None,
                    None,
                )?;
                r.expect(200)?;
                io::copy(&mut r.body.reopen()?, &mut file)?;
            }
        }
        verify(file.path(), d)?;
        file.persist(path)?;
        Ok(())
    }

    pub fn has(&self, d: &Descriptor) -> Result<bool> {
        hex(&d.digest)?;
        match &self.transport {
            Transport::Layout(root) => {
                let path = store::blob(root, &d.digest)?;
                if !path.try_exists()? {
                    return Ok(false);
                }
                verify(&path, d)?;
                Ok(true)
            }
            Transport::Http(base) => {
                let r = request(
                    "HEAD",
                    &base.join(&format!("blobs/{}", d.digest))?,
                    None,
                    None,
                )?;
                if r.status == 404 {
                    return Ok(false);
                }
                r.expect(200)?;
                Ok(true)
            }
        }
    }

    pub fn upload(&self, d: &Descriptor, path: &Path) -> Result<()> {
        verify(path, d)?;
        match &self.transport {
            Transport::Layout(root) => copy_blob(root, d, path)?,
            Transport::Http(base) => {
                let start = base.join("blobs/uploads/")?;
                let r = request("POST", &start, None, None)?;
                r.expect(202)?;
                let mut url = start.join(
                    &r.header("location")
                        .ok_or("registry omitted upload Location")?,
                )?;
                if url.origin() != start.origin() {
                    return Err("upload redirected outside local registry".into());
                }
                url.query_pairs_mut().append_pair("digest", &d.digest);
                request("PUT", &url, Some(path), Some("application/octet-stream"))?.expect(201)?;
            }
        }
        Ok(())
    }

    pub fn publish(&self, manifest: &Descriptor, path: &Path) -> Result<()> {
        verify(path, manifest)?;
        match &self.transport {
            Transport::Layout(root) => {
                copy_blob(root, manifest, path)?;
                let lock = File::options()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(root.join(".index.lock"))?;
                lock.lock()?;
                let mut entries = if root.join("index.json").try_exists()? {
                    read_index(root)?
                } else {
                    Vec::new()
                };
                entries.retain(|d| {
                    d.extra
                        .get("annotations")
                        .and_then(|a| a.get(TAG))
                        .and_then(Value::as_str)
                        != Some(&self.selector)
                });
                let mut m = manifest.clone();
                m.extra
                    .insert("annotations".into(), json!({(TAG):self.selector}));
                entries.push(m);
                atomic(
                    &root.join("oci-layout"),
                    br#"{"imageLayoutVersion":"1.0.0"}"#,
                )?;
                atomic(
                    &root.join("index.json"),
                    &serde_json::to_vec(&layout_index(&entries))?,
                )?;
            }
            Transport::Http(base) => {
                let r = request(
                    "PUT",
                    &base.join(&format!("manifests/{}", self.selector))?,
                    Some(path),
                    Some(MANIFEST),
                )?;
                r.expect(201)?;
                if let Some(d) = r.header("docker-content-digest")
                    && d != manifest.digest
                {
                    return Err("published digest differs from reviewed release".into());
                }
            }
        }
        Ok(())
    }
}

fn read_index(root: &Path) -> Result<Vec<Descriptor>> {
    let index: Value = serde_json::from_reader(File::open(root.join("index.json"))?)?;
    Ok(serde_json::from_value(index["manifests"].clone())?)
}

fn copy_blob(root: &Path, d: &Descriptor, source: &Path) -> Result<()> {
    let dest = store::blob(root, &d.digest)?;
    let parent = dest.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut file = NamedTempFile::new_in(parent)?;
    io::copy(&mut File::open(source)?, &mut file)?;
    file.flush()?;
    verify(file.path(), d)?;
    file.persist(dest)?;
    Ok(())
}

struct Response {
    status: u16,
    headers: String,
    body: NamedTempFile,
}
impl Response {
    fn expect(&self, status: u16) -> Result<()> {
        if status != self.status {
            return Err(
                format!("registry returned HTTP {}, expected {status}", self.status).into(),
            );
        }
        Ok(())
    }
    fn header(&self, key: &str) -> Option<String> {
        self.headers
            .lines()
            .filter_map(|s| s.split_once(':'))
            .filter(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.trim().to_owned())
            .next_back()
    }
}

fn request(
    method: &str,
    url: &Url,
    body: Option<&Path>,
    content_type: Option<&str>,
) -> Result<Response> {
    let output = NamedTempFile::new()?;
    let headers = NamedTempFile::new()?;
    let mut cmd = Command::new("curl");
    cmd.args([
        "--disable",
        "--silent",
        "--show-error",
        "--noproxy",
        "*",
        "--connect-timeout",
        "5",
        "--request",
        method,
        "--header",
    ])
    .arg(format!("Accept: {MANIFEST}"))
    .arg("--dump-header")
    .arg(headers.path())
    .arg("--output")
    .arg(output.path())
    .args(["--write-out", "%{http_code}"]);
    if method == "HEAD" {
        cmd.arg("--head");
    }
    if method == "POST" {
        cmd.args(["--data-binary", ""]);
    }
    if let Some(p) = body {
        cmd.arg("--upload-file").arg(p);
    }
    if let Some(t) = content_type {
        cmd.arg("--header").arg(format!("Content-Type: {t}"));
    }
    let r = cmd.arg("--url").arg(url.as_str()).output()?;
    if !r.status.success() {
        return Err(format!(
            "{method} {url}: {}",
            String::from_utf8_lossy(&r.stderr).trim()
        )
        .into());
    }
    Ok(Response {
        status: std::str::from_utf8(&r.stdout)?.parse()?,
        headers: fs::read_to_string(headers.path())?,
        body: output,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn tag_plus_digest_selects_manifest_by_digest_in_original_repository() {
        let id = format!("sha256:{}", "a".repeat(64));
        let r = Reference::parse(&format!("127.0.0.1:5500/demo/iris:v1@{id}")).unwrap();
        let Transport::Http(base) = r.transport else {
            panic!("expected registry");
        };
        assert_eq!(base.as_str(), "http://127.0.0.1:5500/v2/demo/iris/");
        assert_eq!(r.selector, id);
        assert!(Reference::parse(&format!("localhost/repo:-@{id}")).is_err());
    }

    #[test]
    fn requires_explicit_local_references() {
        for reference in [
            "127.0.0.1:5500/test:v1",
            "localhost:5000/demo/iris:v2",
            "oci:./example:v1",
        ] {
            assert!(Reference::target(reference).is_ok(), "{reference}");
        }
        for reference in [
            "example.org/models:a",
            "127.0.0.1:5000/foo",
            "localhost:5000/../bad:v1",
            "oci:a@sha256:123",
            "localhost/repo:-",
        ] {
            assert!(Reference::parse(reference).is_err(), "{reference}");
        }
    }

    #[test]
    fn tags_remain_readable_by_digest_and_corruption_is_detected() -> Result<()> {
        let tmp = tempdir()?;
        let store = Store::new(tmp.path().join("cache"))?;
        let layout = tmp.path().join("destination");
        let dest = Reference::target(&format!("oci:{}:candidate", layout.display()))?;
        let first = store.put_bytes(b"first", MANIFEST)?;
        let second = store.put_bytes(b"second", MANIFEST)?;
        dest.publish(&first, &store.path(&first.digest)?)?;
        dest.publish(&second, &store.path(&second.digest)?)?;
        assert_eq!(dest.manifest()?, b"second");
        let pinned = Reference::parse(&format!("oci:{}@{}", layout.display(), first.digest))?;
        assert_eq!(pinned.manifest()?, b"first");
        fs::write(store::blob(&layout, &first.digest)?, b"XXXXX")?;
        assert!(pinned.manifest().is_err());
        assert!(dest.has(&first).is_err());
        Ok(())
    }
}
