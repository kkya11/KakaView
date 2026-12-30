use std::fs::File;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_END, STREAM_SEEK_SET};

const SEARCH_CHUNK: u64 = 256 * 1024;

pub enum Source {
    Path(PathBuf),
    Stream(IStream),
}

impl Source {
    pub fn open_reader(&self) -> Option<Reader> {
        match self {
            Source::Path(path) => Reader::from_file(path),
            Source::Stream(stream) => Reader::from_stream(stream),
        }
    }
}

enum Backing {
    File(File),
    Stream(IStream),
}

pub struct Reader {
    backing: Backing,
    len: u64,
}

impl Reader {
    pub fn from_file(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        Some(Self {
            backing: Backing::File(file),
            len,
        })
    }

    pub fn from_stream(stream: &IStream) -> Option<Self> {
        let stream = stream.clone();
        let len = unsafe {
            let mut stat = STATSTG::default();
            if stream.Stat(&mut stat, STATFLAG_NONAME).is_ok() && stat.cbSize > 0 {
                stat.cbSize
            } else {
                let mut end = 0u64;
                stream
                    .Seek(0, STREAM_SEEK_END, Some(&mut end as *mut u64))
                    .ok()?;
                stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
                end
            }
        };
        if len == 0 {
            return None;
        }
        Some(Self {
            backing: Backing::Stream(stream),
            len,
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> bool {
        if offset >= self.len {
            return false;
        }
        let want = (buf.len() as u64).min(self.len - offset) as usize;
        match &self.backing {
            Backing::File(file) => {
                let mut done = 0usize;
                while done < want {
                    match file.seek_read(&mut buf[done..want], offset + done as u64) {
                        Ok(0) => break,
                        Ok(n) => done += n,
                        Err(_) => break,
                    }
                }
                done == want
            }
            Backing::Stream(stream) => unsafe {
                if stream
                    .Seek(offset as i64, STREAM_SEEK_SET, None)
                    .is_err()
                {
                    return false;
                }
                let mut done = 0usize;
                while done < want {
                    let mut got = 0u32;
                    let hr = stream.Read(
                        buf[done..want].as_mut_ptr().cast(),
                        (want - done) as u32,
                        Some(&mut got as *mut u32),
                    );
                    if hr.is_err() || got == 0 {
                        break;
                    }
                    done += got as usize;
                }
                done == want
            },
        }
    }

    pub fn read_slice(&self, offset: u64, len: u64) -> Option<Vec<u8>> {
        if offset.checked_add(len)? > self.len {
            return None;
        }
        if len == 0 {
            return Some(Vec::new());
        }
        let mut buf = vec![0u8; len as usize];
        self.read_at(offset, &mut buf).then_some(buf)
    }

    pub fn find_bytes(&self, start: u64, end: u64, needle: &[u8]) -> Option<u64> {
        if needle.is_empty() || end > self.len || start >= end {
            return None;
        }
        let overlap = needle.len().saturating_sub(1) as u64;
        let mut pos = start;
        let mut carry: Vec<u8> = Vec::new();
        while pos < end {
            let chunk = (end - pos).min(SEARCH_CHUNK);
            let data = self.read_slice(pos, chunk)?;
            let window_start = pos - carry.len() as u64;
            let mut window = std::mem::take(&mut carry);
            window.extend_from_slice(&data);
            if let Some(idx) = window.windows(needle.len()).position(|w| w == needle) {
                return Some(window_start + idx as u64);
            }
            let keep = (overlap as usize).min(window.len());
            carry = window[window.len() - keep..].to_vec();
            pos += chunk;
        }
        None
    }
}
