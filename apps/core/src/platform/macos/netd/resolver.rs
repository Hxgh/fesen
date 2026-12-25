use super::{RESOLVER_DIR, RESOLVER_HEADER, RESOLVER_PATH};
use std::{
    ffi::CString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    net::Ipv4Addr,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

pub(super) struct Resolver<'a>(pub &'a Path);

impl Resolver<'_> {
    pub fn system() -> Self {
        Self(Path::new(RESOLVER_PATH))
    }

    fn managed(&self) -> io::Result<Option<bool>> {
        let dir = self.0.parent().unwrap();
        let owner = if dir == Path::new(RESOLVER_DIR) {
            0
        } else {
            unsafe { libc::geteuid() }
        };
        match dir.symlink_metadata() {
            Ok(meta) if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o022 != 0 => {
                return Ok(Some(false));
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.0)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(Some(false)),
            Err(e) => return Err(e),
        };
        if !file.metadata()?.is_file() {
            return Ok(Some(false));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(RESOLVER_HEADER.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(Some(
            bytes.strip_suffix(b"\n").unwrap_or(&bytes) == RESOLVER_HEADER.as_bytes(),
        ))
    }

    pub fn available(&self, configured: bool) -> bool {
        match self.managed() {
            Ok(Some(true)) => true,
            Ok(None) => !configured,
            _ => false,
        }
    }

    pub fn configure(&self, dns: Option<Ipv4Addr>) -> io::Result<bool> {
        let existing = self.managed()?;
        if existing == Some(false) {
            return Ok(false);
        }
        let Some(ip) = dns else {
            if existing.is_some() {
                fs::remove_file(self.0)?;
            }
            return Ok(true);
        };
        let dir = self.0.parent().unwrap();
        if dir == Path::new(RESOLVER_DIR) && !dir.exists() {
            fs::create_dir(dir)?;
        }
        let tmp = dir.join(format!(".fesen-{:016x}", rand::random::<u64>()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        let result = (|| {
            writeln!(file, "{RESOLVER_HEADER}\nnameserver {ip}")?;
            file.sync_all()?;
            match self.managed()? {
                Some(false) => return Ok(false),
                Some(true) => fs::rename(&tmp, self.0)?,
                None => {
                    let src = CString::new(tmp.as_os_str().as_bytes())?;
                    let dst = CString::new(self.0.as_os_str().as_bytes())?;
                    if unsafe { libc::renamex_np(src.as_ptr(), dst.as_ptr(), libc::RENAME_EXCL) }
                        != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
            }
            Ok(true)
        })();
        let _ = fs::remove_file(tmp);
        result
    }
}

#[test]
fn keeps_custom_files_and_links_and_only_removes_marked_files() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fesen");
    let resolver = Resolver(&path);
    let ip = Some(Ipv4Addr::new(192, 0, 2, 1));
    assert!(resolver.configure(ip).unwrap());
    assert!(resolver.configure(ip).unwrap());
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .starts_with(RESOLVER_HEADER)
    );
    assert!(resolver.configure(None).unwrap());
    assert!(!path.exists());
    assert!(resolver.available(false));
    assert!(!resolver.available(true));
    let custom = format!("{RESOLVER_HEADER} custom\n");
    fs::write(&path, &custom).unwrap();
    assert!(!resolver.available(false));
    for dns in [ip, None] {
        assert!(!resolver.configure(dns).unwrap());
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), custom);
    fs::remove_file(&path).unwrap();
    let target = dir.path().join("other");
    fs::write(&target, RESOLVER_HEADER).unwrap();
    symlink(&target, &path).unwrap();
    for dns in [ip, None] {
        assert!(!resolver.configure(dns).unwrap());
    }
    assert!(path.is_symlink() && target.exists());
}
