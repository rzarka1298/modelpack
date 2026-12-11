use crate::{
    Result,
    store::{Descriptor, LAYER, Store, atomic, digest, hex, verify},
};
use flate2::{Compression, GzBuilder};
use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};
use walkdir::WalkDir;

// POSIX ustar. Reject unrepresentable entries instead of silently truncating names or sizes.
fn octal(field: &mut [u8], value: u64) -> Result<()> {
    let val = format!("{:0width$o}", value, width = field.len() - 1);
    if val.len() >= field.len() {
        return Err("value too large for ustar header".into());
    }
    field[..val.len()].copy_from_slice(val.as_bytes());
    Ok(())
}

fn header(path: &str, mode: u32, size: u64, directory: bool) -> Result<[u8; 512]> {
    let mut h = [0u8; 512];
    let (prefix, name) = if path.len() <= 100 {
        ("", path)
    } else {
        let split = path
            .match_indices('/')
            .map(|(i, _)| i)
            .rev()
            .find(|i| *i <= 155 && path.len() - i - 1 <= 100)
            .ok_or("path too long for ustar")?;
        (&path[..split], &path[split + 1..])
    };
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    octal(&mut h[100..108], (mode & 0o7777) as u64)?;
    for field in [108..116, 116..124, 136..148, 329..337, 337..345] {
        octal(&mut h[field], 0)?;
    }
    octal(&mut h[124..136], size)?;
    h[148..156].fill(b' ');
    h[156] = if directory { b'5' } else { b'0' };
    h[257..265].copy_from_slice(b"ustar\x0000");
    let sum = h.iter().map(|&x| x as u64).sum();
    octal(&mut h[148..155], sum)?;
    Ok(h)
}

pub fn pack(store: &Store, source: &Path, dest: &str) -> Result<(Descriptor, String)> {
    let dest = dest.strip_prefix('/').ok_or("dest must be absolute")?;
    if dest
        .split('/')
        .any(|p| p.is_empty() || p == "." || p == ".." || p.starts_with(".wh."))
    {
        return Err("dest must be a normalized non-root directory without whiteouts".into());
    }
    if !source.symlink_metadata()?.is_dir() {
        return Err(format!("expected component directory {}", source.display()).into());
    }
    if store.root.starts_with(source.canonicalize()?) {
        return Err("cache inside component directory".into());
    }
    let tar = store.temp()?;
    let mut out = BufWriter::new(tar.as_file());
    for entry in WalkDir::new(source).follow_links(false).sort_by_file_name() {
        let entry = entry?;
        let rel = entry
            .path()
            .strip_prefix(source)?
            .to_str()
            .ok_or("non-UTF8 filename")?;
        if rel.split('/').any(|p| p.starts_with(".wh.")) {
            return Err("OCI whiteout names are reserved".into());
        }
        let name = if rel.is_empty() {
            dest.to_owned()
        } else {
            format!("{dest}/{rel}")
        };
        let meta = entry.path().symlink_metadata()?;
        if !(meta.is_file() || meta.is_dir()) {
            return Err(format!("unsupported component entry: {name}").into());
        }
        let size = if meta.is_dir() { 0 } else { meta.len() };
        out.write_all(&header(
            &name,
            meta.permissions().mode(),
            size,
            meta.is_dir(),
        )?)?;
        if meta.is_file() {
            if io::copy(&mut File::open(entry.path())?, &mut out)? != size {
                return Err("file size changed during packaging".into());
            }
            out.write_all(&[0u8; 512][..((512 - size % 512) % 512) as usize])?;
        }
    }
    out.write_all(&[0u8; 1024])?;
    out.flush()?;
    drop(out);
    let diff_id = digest(&mut tar.reopen()?)?;
    let key = store.root.join("gzip6-os255-v1").join(hex(&diff_id)?);
    if let Ok(data) = fs::read(&key)
        && let Ok(desc) = serde_json::from_slice::<Descriptor>(&data)
        && desc.media_type == LAYER
        && store
            .path(&desc.digest)
            .and_then(|p| verify(&p, &desc))
            .is_ok()
    {
        return Ok((desc, diff_id));
    }
    let mut output = store.temp()?;
    let mut gz = GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(output.as_file_mut(), Compression::new(6));
    io::copy(&mut tar.reopen()?, &mut gz)?;
    gz.finish()?;
    let desc = store.put(output, LAYER)?;
    atomic(&key, &serde_json::to_vec(&desc)?)?;
    Ok((desc, diff_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn diff_id_hashes_the_tar_and_rebuilds_are_stable() -> Result<()> {
        let tmp = tempdir()?;
        let input = tmp.path().join("input");
        fs::create_dir(&input)?;
        fs::write(input.join("b"), "two")?;
        fs::write(input.join("a"), "one")?;
        let store = Store::new(tmp.path().join("cache"))?;
        let (first, diff) = pack(&store, &input, "/srv")?;
        assert_eq!(
            diff,
            digest(&mut GzDecoder::new(File::open(store.path(&first.digest)?)?))?
        );
        fs::remove_file(input.join("a"))?;
        fs::write(input.join("a"), "one")?;
        let clean = Store::new(tmp.path().join("clean"))?;
        assert_eq!(pack(&clean, &input, "/srv")?.0.digest, first.digest);
        assert_ne!(pack(&store, &input, "/app")?.1, diff);
        fs::set_permissions(input.join("a"), fs::Permissions::from_mode(0o700))?;
        assert_ne!(pack(&store, &input, "/srv")?.1, diff);
        Ok(())
    }

    #[test]
    fn rejects_paths_that_do_not_represent_regular_image_content() -> Result<()> {
        let tmp = tempdir()?;
        let store = Store::new(tmp.path().join("cache"))?;
        let input = tmp.path().join("input");
        fs::create_dir(&input)?;
        for dest in ["/", "relative", "/a/../b", "/a//b"] {
            assert!(pack(&store, &input, dest).is_err());
        }
        symlink("../cache", input.join("link"))?;
        assert!(pack(&store, &input, "/srv").is_err());
        fs::remove_file(input.join("link"))?;
        fs::write(input.join(".wh.data"), "")?;
        assert!(pack(&store, &input, "/srv").is_err());
        Ok(())
    }

    #[test]
    fn encodes_long_ustar_names_without_truncation() -> Result<()> {
        let prefix = "a".repeat(120);
        let name = "b".repeat(90);
        let hdr = header(&format!("{prefix}/{name}"), 0o755, 7, false)?;
        assert_eq!(&hdr[345..465], prefix.as_bytes());
        assert_eq!(&hdr[..90], name.as_bytes());
        assert_eq!(&hdr[257..263], b"ustar\0");
        assert_eq!(&hdr[263..265], b"00");
        assert!(header(&"a".repeat(101), 0o755, 0, false).is_err());
        Ok(())
    }
}
