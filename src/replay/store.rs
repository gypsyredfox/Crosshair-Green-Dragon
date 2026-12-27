//! The last minutes of video and sound, already compressed. They live in a temporary file that Windows keeps in its
//! cache and deletes by itself, so the program's own memory stays small and the game can take the cache back if it
//! needs memory. Pieces still in use by a clip being saved are never written over.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};

const BLOCK: u64 = 8 << 20;

/// Numbers of the blocks nobody uses any more.
type Free = Arc<Mutex<Vec<u32>>>;

struct Block {
    index: u32,
    free: Free,
}
impl Drop for Block {
    fn drop(&mut self) {
        if let Ok(mut f) = self.free.lock() {
            f.push(self.index);
        }
    }
}

/// A compressed picture or block of sound. `time`: video slot, or sound frame number.
#[derive(Clone)]
pub struct Packet {
    pub time: i64,
    pub size: u32,
    pub key: bool,
    at: u64,
    /// Kept so that its place in the file is not reused.
    _block: Arc<Block>,
}

pub struct Store {
    file: Arc<File>,
    free: Free,
    blocks: u32,
    current: Option<(Arc<Block>, u64)>,
    pub video: VecDeque<Packet>,
    pub audio: VecDeque<Packet>,
}

impl Store {
    pub fn create(path: &Path) -> io::Result<Store> {
        const TEMPORARY: u32 = 0x100;
        const DELETE_ON_CLOSE: u32 = 0x0400_0000;
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).share_mode(7).attributes(TEMPORARY).custom_flags(DELETE_ON_CLOSE).open(path)?;
        Ok(Store { file: Arc::new(file), free: Default::default(), blocks: 0, current: None, video: Default::default(), audio: Default::default() })
    }

    fn put(&mut self, data: &[u8]) -> io::Result<(Arc<Block>, u64)> {
        let n = data.len() as u64;
        if n > BLOCK {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if self.current.as_ref().is_none_or(|c| c.1 + n > BLOCK) {
            self.current = None;
            let index = self.free.lock().ok().and_then(|mut f| f.pop()).unwrap_or_else(|| {
                self.blocks += 1;
                self.blocks - 1
            });
            self.current = Some((Arc::new(Block { index, free: self.free.clone() }), 0));
        }
        let c = self.current.as_mut().unwrap();
        let at = c.0.index as u64 * BLOCK + c.1;
        c.1 += n;
        let mut done = 0;
        while done < data.len() {
            done += self.file.seek_write(&data[done..], at + done as u64)?;
        }
        Ok((c.0.clone(), at))
    }

    pub fn push_video(&mut self, time: i64, key: bool, data: &[u8]) -> io::Result<()> {
        let (block, at) = self.put(data)?;
        self.video.push_back(Packet { time, size: data.len() as u32, key, at, _block: block });
        Ok(())
    }
    pub fn push_audio(&mut self, time: i64, data: &[u8]) -> io::Result<()> {
        let (block, at) = self.put(data)?;
        self.audio.push_back(Packet { time, size: data.len() as u32, key: true, at, _block: block });
        Ok(())
    }

    /// Forgets what is older than `video` (keeping the key picture it depends on) and `audio`.
    pub fn trim(&mut self, video: i64, audio: i64) {
        while let Some(next) = self.video.iter().skip(1).position(|p| p.key).map(|i| i + 1) {
            if self.video[next].time > video {
                break;
            }
            self.video.drain(..next);
        }
        while self.audio.get(1).is_some_and(|p| p.time <= audio) {
            self.audio.pop_front();
        }
    }

    pub fn reader(&self) -> Reader {
        Reader(self.file.clone())
    }
}

/// Reads packets without holding the store.
#[derive(Clone)]
pub struct Reader(Arc<File>);

impl Reader {
    pub fn read(&self, p: &Packet, into: &mut Vec<u8>) -> io::Result<()> {
        let from = into.len();
        into.resize(from + p.size as usize, 0);
        let mut done = 0;
        while done < p.size as usize {
            let n = self.0.seek_read(&mut into[from + done..], p.at + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_minutes_and_reuses_space() {
        let path = std::env::temp_dir().join(format!("cgd-store-{}", std::process::id()));
        let mut s = Store::create(&path).unwrap();
        let r = s.reader();
        let mut held = None;
        for i in 0..600i64 {
            s.push_video(i, i % 60 == 0, &vec![i as u8; 500_000]).unwrap();
            s.push_audio(i, &[i as u8; 10]).unwrap();
            s.trim(i - 90, i - 90);
            if i == 100 {
                held = Some(s.video.front().unwrap().clone());
            }
        }
        // Starts at a key picture, at least 90 back; the file did not grow past that.
        assert!(s.video[0].key && s.video[0].time <= 509 && s.video[0].time > 400);
        assert!(s.blocks < 14, "{}", s.blocks);
        // What a clip being saved holds was not written over.
        let h = held.unwrap();
        let mut b = vec![];
        r.read(&h, &mut b).unwrap();
        assert!(b.len() == 500_000 && b.iter().all(|x| *x == h.time as u8));
        drop((s, r));
        assert!(!path.exists());
    }
}
