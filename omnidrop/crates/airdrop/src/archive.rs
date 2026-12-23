//! The upload body: a cpio archive, compressed with gzip or with Apple's block format "dvzip".

use crate::names;
use flate2::{Compression, read::GzDecoder, read::ZlibDecoder, write::ZlibEncoder};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

const TRAILER: &[u8] = b"TRAILER!!!";
const TYPE_MASK: u32 = 0o170000;
const TYPE_DIR: u32 = 0o040000;
const TYPE_FILE: u32 = 0o100000;
/// The largest size that fits a portable cpio header: 11 octal digits, just under 8 GiB.
const MAX_FILE_SIZE: u64 = (1 << 33) - 1;
const MAX_NAME: u64 = 64 * 1024;

const DVZIP_BLOCK: usize = 64 * 1024;
const DVZIP_STORED: u32 = 1 << 31;
const DVZIP_MAX_BLOCK: u32 = 16 * 1024 * 1024;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

// ---- dvzip ----

/// Decodes dvzip: blocks of a big-endian length followed by a zlib stream. The top bit of the
/// length marks a block that is stored uncompressed.
pub struct DvzipReader<R> {
    inner: R,
    block: io::Cursor<Vec<u8>>,
}

impl<R: Read> DvzipReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, block: io::Cursor::default() }
    }

    /// Loads the next block. Returns false at the end of the stream.
    fn next_block(&mut self) -> io::Result<bool> {
        let mut header = [0; 4];
        if self.inner.read(&mut header[..1])? == 0 {
            return Ok(false);
        }
        self.inner.read_exact(&mut header[1..])?;
        let header = u32::from_be_bytes(header);
        let len = header & !DVZIP_STORED;
        if len > DVZIP_MAX_BLOCK {
            return Err(invalid("dvzip block is too large"));
        }
        let mut raw = Vec::new();
        if (&mut self.inner).take(len.into()).read_to_end(&mut raw)? < len as usize {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if header & DVZIP_STORED == 0 {
            let mut out = Vec::new();
            let limit = u64::from(DVZIP_MAX_BLOCK);
            let n = ZlibDecoder::new(&raw[..]).take(limit + 1).read_to_end(&mut out)?;
            if n as u64 > limit {
                return Err(invalid("dvzip block is too large"));
            }
            raw = out;
        }
        self.block = io::Cursor::new(raw);
        Ok(true)
    }
}

impl<R: Read> Read for DvzipReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.block.read(buf)?;
            if n > 0 || !self.next_block()? {
                return Ok(n);
            }
        }
    }
}

pub struct DvzipWriter<W: Write> {
    inner: W,
    pending: Vec<u8>,
}

impl<W: Write> DvzipWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner, pending: Vec::with_capacity(DVZIP_BLOCK) }
    }

    fn write_block(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
        zlib.write_all(&self.pending)?;
        let packed = zlib.finish()?;
        let (flag, data) = if packed.len() < self.pending.len() {
            (0, &packed)
        } else {
            (DVZIP_STORED, &self.pending)
        };
        self.inner.write_all(&(data.len() as u32 | flag).to_be_bytes())?;
        self.inner.write_all(data)?;
        self.pending.clear();
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.write_block()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for DvzipWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(DVZIP_BLOCK - self.pending.len());
        self.pending.extend_from_slice(&buf[..n]);
        if self.pending.len() == DVZIP_BLOCK {
            self.write_block()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// ---- reading cpio ----

struct Entry {
    mode: u32,
    size: u64,
    name: Vec<u8>,
    /// Newer cpio variants pad file data to this many bytes.
    align: u64,
}

fn field(raw: &[u8], radix: u32) -> io::Result<u64> {
    std::str::from_utf8(raw)
        .ok()
        .and_then(|s| u64::from_str_radix(s, radix).ok())
        .ok_or_else(|| invalid("corrupt cpio header"))
}

fn skip(r: &mut impl Read, n: u64) -> io::Result<()> {
    if io::copy(&mut r.take(n), &mut io::sink())? < n {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn padding(len: u64, align: u64) -> u64 {
    len.next_multiple_of(align) - len
}

fn read_entry(r: &mut impl Read) -> io::Result<Entry> {
    let mut magic = [0; 6];
    r.read_exact(&mut magic)?;
    let (mode, name_len, size, header_len, align) = match &magic {
        b"070707" => {
            let mut h = [0; 70];
            r.read_exact(&mut h)?;
            (field(&h[12..18], 8)?, field(&h[53..59], 8)?, field(&h[59..70], 8)?, 76, 1)
        }
        b"070701" | b"070702" => {
            let mut h = [0; 104];
            r.read_exact(&mut h)?;
            (field(&h[8..16], 16)?, field(&h[88..96], 16)?, field(&h[48..56], 16)?, 110, 4)
        }
        _ => return Err(invalid("upload is not a cpio archive")),
    };
    if !(1..=MAX_NAME).contains(&name_len) {
        return Err(invalid("cpio entry name has an invalid length"));
    }
    let mut name = vec![0; name_len as usize];
    r.read_exact(&mut name)?;
    if name.pop() != Some(0) {
        return Err(invalid("cpio entry name is not terminated"));
    }
    skip(r, padding(header_len + name_len, align))?;
    Ok(Entry { mode: mode as u32, size, name, align })
}

fn decompress(body: impl Read + 'static) -> io::Result<Box<dyn BufRead>> {
    let mut body = BufReader::new(body);
    let start = body.fill_buf()?;
    Ok(if start.starts_with(b"070") {
        Box::new(body)
    } else if start.starts_with(&[0x1f, 0x8b]) || start == [0x1f] {
        Box::new(BufReader::new(GzDecoder::new(body)))
    } else {
        Box::new(BufReader::new(DvzipReader::new(body)))
    })
}

/// Unpacks an upload into `dest`, which must be a new, empty folder.
///
/// Only regular files and folders are created. Links and device nodes are skipped, so nothing
/// in the archive can redirect a later entry outside `dest`. A path that points outside it is an
/// error. Returns once the archive's trailer
/// has been read, because iOS may leave the request body open after it.
pub fn unpack(
    body: impl Read + 'static,
    dest: &Path,
    mut on_bytes: impl FnMut(u64),
) -> io::Result<()> {
    let mut r = decompress(body)?;
    loop {
        let entry = read_entry(&mut r)?;
        if entry.name == TRAILER {
            return Ok(());
        }
        let Some(path) = names::safe_relative(&entry.name) else {
            return Err(invalid("the upload contains an unsafe file path"));
        };
        let is_root = path.as_os_str().is_empty();
        let path = dest.join(path);
        match entry.mode & TYPE_MASK {
            TYPE_FILE if !is_root => {
                let parent = path.parent().expect("path is inside dest");
                fs::create_dir_all(parent)?;
                let mut file = OpenOptions::new().write(true).create_new(true).open(&path)?;
                copy_exact(&mut r, &mut file, entry.size, &mut on_bytes)?;
            }
            TYPE_DIR => {
                fs::create_dir_all(path)?;
                skip(&mut r, entry.size)?;
            }
            _ => {
                tracing::info!("skipping a special file in the upload");
                skip(&mut r, entry.size)?;
            }
        }
        skip(&mut r, padding(entry.size, entry.align))?;
    }
}

fn copy_exact(
    r: &mut impl Read,
    w: &mut impl Write,
    mut left: u64,
    on_bytes: &mut impl FnMut(u64),
) -> io::Result<()> {
    let mut buf = vec![0; 64 * 1024];
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = r.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        w.write_all(&buf[..n])?;
        left -= n as u64;
        on_bytes(n as u64);
    }
    Ok(())
}

// ---- writing cpio ----

struct Source {
    /// Path inside the archive, such as `./photo.jpg`.
    name: String,
    /// `None` for folders.
    file: Option<PathBuf>,
    size: u64,
}

/// One of the files or folders the user picked.
pub struct TopLevel {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// The files to send, listed before the transfer so that its size is known up front.
pub struct Manifest {
    sources: Vec<Source>,
    pub top_level: Vec<TopLevel>,
    /// Sum of all file sizes.
    pub content_size: u64,
}

impl Manifest {
    pub fn scan(paths: &[PathBuf]) -> io::Result<Self> {
        let mut sources = vec![Source { name: ".".into(), file: None, size: 0 }];
        let mut top_level: Vec<TopLevel> = Vec::new();
        for path in paths {
            // Resolves names such as `..`, which have no usable file name of their own.
            let path = path.canonicalize()?;
            let base = path
                .file_name()
                .ok_or_else(|| invalid(format!("cannot send {}", path.display())))?
                .to_string_lossy();
            let name = unique_name(&base, &top_level);
            let mut size = 0;
            for item in walkdir::WalkDir::new(&path) {
                let item = item?;
                let kind = item.file_type();
                if !kind.is_file() && !kind.is_dir() {
                    tracing::info!("not sending special file {}", item.path().display());
                    continue;
                }
                let mut inside = format!("./{name}");
                let rest = item.path().strip_prefix(&path).expect("walk stays below its root");
                for part in rest {
                    inside.push('/');
                    inside.push_str(&part.to_string_lossy());
                }
                let len = if kind.is_file() { item.metadata()?.len() } else { 0 };
                if len > MAX_FILE_SIZE {
                    let message = format!("{base} contains a file over 8 GiB, AirDrop's limit");
                    return Err(io::Error::new(io::ErrorKind::FileTooLarge, message));
                }
                size += len;
                let file = kind.is_file().then(|| item.path().to_owned());
                sources.push(Source { name: inside, file, size: len });
            }
            top_level.push(TopLevel { name, is_dir: path.is_dir(), size });
        }
        let content_size = top_level.iter().map(|t| t.size).sum();
        Ok(Self { sources, top_level, content_size })
    }

    /// The exact length of the uncompressed archive.
    pub fn archive_size(&self) -> u64 {
        let entry = |name_len: usize, size: u64| 76 + name_len as u64 + 1 + size;
        self.sources.iter().map(|s| entry(s.name.len(), s.size)).sum::<u64>()
            + entry(TRAILER.len(), 0)
    }

    pub fn write(&self, w: &mut impl Write, mut on_bytes: impl FnMut(u64)) -> io::Result<()> {
        for (i, source) in self.sources.iter().enumerate() {
            let mode = if source.file.is_some() { TYPE_FILE | 0o644 } else { TYPE_DIR | 0o755 };
            write_header(w, i + 1, mode, source.name.as_bytes(), source.size)?;
            if let Some(path) = &source.file {
                // A file that grew meanwhile is cut at its announced size; one that shrank fails.
                copy_exact(&mut File::open(path)?, w, source.size, &mut on_bytes).map_err(|e| {
                    io::Error::new(e.kind(), format!("reading {}: {e}", path.display()))
                })?;
            }
        }
        write_header(w, 0, 0, TRAILER, 0)
    }
}

fn unique_name(base: &str, taken: &[TopLevel]) -> String {
    let is_taken = |n: &str| taken.iter().any(|t| t.name == n);
    if !is_taken(base) {
        return base.to_owned();
    }
    let (stem, ext) = match base.rfind('.') {
        Some(dot) if dot > 0 => base.split_at(dot),
        _ => (base, ""),
    };
    (2u32..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|n| !is_taken(n))
        .expect("some number is unused")
}

fn write_header(
    w: &mut impl Write,
    inode: usize,
    mode: u32,
    name: &[u8],
    size: u64,
) -> io::Result<()> {
    let inode = inode & 0o777777;
    let name_len = name.len() + 1;
    if name_len > 0o777777 {
        return Err(invalid("file path is too long"));
    }
    // Fields: magic, dev, inode, mode, uid, gid, links, rdev, mtime, name length, file size.
    write!(
        w,
        "070707{:06o}{inode:06o}{mode:06o}{:06o}{:06o}{:06o}{:06o}{:011o}{name_len:06o}{size:011o}",
        0, 0, 0, 1, 0, 0
    )?;
    w.write_all(name)?;
    w.write_all(&[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, mode: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_header(&mut out, 1, mode, name.as_bytes(), data.len() as u64).unwrap();
        out.extend_from_slice(data);
        out
    }

    fn unpack_bytes(body: Vec<u8>) -> (tempfile::TempDir, io::Result<()>) {
        let dir = tempfile::tempdir().unwrap();
        let result = unpack(io::Cursor::new(body), &dir.path().join("in"), |_| {});
        (dir, result)
    }

    #[test]
    fn dvzip_round_trip_with_compressed_and_stored_blocks() {
        let mut data = vec![7; 100_000];
        data.extend((0..200_000).map(|_| rand::random::<u8>()));
        let mut w = DvzipWriter::new(Vec::new());
        w.write_all(&data).unwrap();
        let packed = w.finish().unwrap();
        assert_eq!(packed[0] & 0x80, 0, "first block is compressible");
        assert!(packed.len() > 200_000 && packed.len() < 250_000);
        let mut back = Vec::new();
        DvzipReader::new(&packed[..]).read_to_end(&mut back).unwrap();
        assert!(back == data);
        let cut = &packed[..packed.len() - 1];
        assert!(DvzipReader::new(cut).read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn dvzip_rejects_oversized_blocks() {
        let mut bomb = ZlibEncoder::new(Vec::new(), Compression::best());
        io::copy(&mut io::repeat(0).take(20 << 20), &mut bomb).unwrap();
        let bomb = bomb.finish().unwrap();
        let mut body = (bomb.len() as u32).to_be_bytes().to_vec();
        body.extend(bomb);
        assert!(DvzipReader::new(&body[..]).read_to_end(&mut Vec::new()).is_err());
        let huge = 0x7fff_ffffu32.to_be_bytes();
        assert!(DvzipReader::new(&huge[..]).read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn manifest_round_trip() {
        let src = tempfile::tempdir().unwrap();
        let folder = src.path().join("Fotos ü");
        fs::create_dir_all(folder.join("sub/empty")).unwrap();
        fs::write(folder.join("sub/a.bin"), vec![1; 70_000]).unwrap();
        fs::create_dir(src.path().join("other")).unwrap();
        fs::write(src.path().join("a.txt"), "one").unwrap();
        fs::write(src.path().join("other/a.txt"), "two").unwrap();
        let paths = [folder, src.path().join("a.txt"), src.path().join("other/a.txt")];
        let manifest = Manifest::scan(&paths).unwrap();
        assert_eq!(manifest.content_size, 70_006);

        let mut body = Vec::new();
        manifest.write(&mut body, |_| {}).unwrap();
        assert_eq!(body.len() as u64, manifest.archive_size());
        let (dir, result) = unpack_bytes(body);
        result.unwrap();
        let out = dir.path().join("in");
        assert_eq!(fs::read(out.join("Fotos ü/sub/a.bin")).unwrap(), vec![1; 70_000]);
        assert!(out.join("Fotos ü/sub/empty").is_dir());
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"one");
        assert_eq!(fs::read(out.join("a (2).txt")).unwrap(), b"two");
    }

    #[test]
    fn links_are_skipped() {
        let mut body = entry("./link", 0o120777, b"/etc");
        body.extend(entry("./link/file", TYPE_FILE, b"x"));
        body.extend(entry("TRAILER!!!", 0, b""));
        let (dir, result) = unpack_bytes(body);
        result.unwrap();
        // The symlink was skipped, so `link` is an ordinary folder.
        assert!(dir.path().join("in/link").symlink_metadata().unwrap().is_dir());
    }

    #[test]
    fn paths_outside_the_target_fail() {
        for name in ["../escape", "./a/../../escape", "/tmp/omnidrop-escape"] {
            let mut body = entry(name, TYPE_FILE, b"x");
            body.extend(entry("TRAILER!!!", 0, b""));
            let (dir, result) = unpack_bytes(body);
            assert!(result.is_err());
            assert!(!dir.path().join("escape").exists());
            assert!(!Path::new("/tmp/omnidrop-escape").exists());
        }
    }

    #[test]
    fn truncated_and_corrupt_archives_fail() {
        let whole = entry("./a", TYPE_FILE, b"hello");
        assert!(unpack_bytes(whole.clone()).1.is_err(), "missing trailer");
        assert!(unpack_bytes(whole[..whole.len() - 1].to_vec()).1.is_err());
        assert!(unpack_bytes(b"070707garbage".to_vec()).1.is_err());
        assert!(unpack_bytes(Vec::new()).1.is_err());
    }
}
