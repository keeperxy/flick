//! Packet framing and PSI assembly shared by playback and teletext.
use anyhow::{Result, bail};

pub const SYNC: u8 = 0x47;
/// Where packets are: 188 bytes, or 192 with a 4-byte timecode (M2TS),
/// or 204 with Reed-Solomon parity, from the first sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub size: usize,
    pub lead: usize,
    pub start: u64,
}

/// Packets from the first sync in `head`, which can follow a recorder's
/// own header (Topfield's `.rec` has one).
pub fn geometry(head: &[u8]) -> Result<Geometry> {
    for (size, lead) in [(188, 0), (192, 4), (204, 0)] {
        for start in 0..head.len().saturating_sub(4 * size + lead) {
            let synced = (0..5).all(|k| head.get(start + lead + k * size) == Some(&SYNC));
            if synced {
                return Ok(Geometry {
                    size,
                    lead,
                    start: start as u64,
                });
            }
        }
    }
    bail!("Not an MPEG transport stream")
}

pub fn packets_from(
    mut file: impl std::io::Read,
    geometry: Geometry,
    from: u64,
    mut visit: impl FnMut(u64, &[u8]) -> Result<bool>,
) -> Result<()> {
    const CHUNK: usize = 1 << 20;
    let size = geometry.size;
    let lead = geometry.lead;
    let mut buffer = vec![0u8; CHUNK];
    let (mut base, mut len, mut at) = (from, 0usize, 0usize);
    let mut eof = false;
    let mut lost = false;
    loop {
        if !eof && len - at < 2 * size {
            buffer.copy_within(at..len, 0);
            base += at as u64;
            len -= at;
            at = 0;
            while len < buffer.len() {
                let read = file.read(&mut buffer[len..])?;
                if read == 0 {
                    eof = true;
                    break;
                }
                len += read;
            }
        }
        if at + size > len {
            return Ok(());
        }
        let synced = buffer[at + lead] == SYNC
            && (!lost || at + size + lead >= len || buffer[at + size + lead] == SYNC);
        if !synced {
            lost = true;
            at += 1;
            continue;
        }
        lost = false;
        if !visit(base + at as u64, &buffer[at + lead..at + lead + 188])? {
            return Ok(());
        }
        at += size;
    }
}

/// A pointer field can finish an old section and start several new ones.
#[derive(Default)]
pub struct Section {
    data: Vec<u8>,
}

impl Section {
    pub fn push(&mut self, start: bool, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut complete = Vec::new();
        if start {
            let Some((&pointer, rest)) = payload.split_first() else {
                return complete;
            };
            let Some((tail, next)) = rest.split_at_checked(pointer as usize) else {
                self.data.clear();
                return complete;
            };
            if !self.data.is_empty() {
                self.append(tail, &mut complete);
            }
            self.data.clear();
            self.append(next, &mut complete);
        } else if !self.data.is_empty() {
            self.append(payload, &mut complete);
        }
        complete
    }

    fn append(&mut self, payload: &[u8], complete: &mut Vec<Vec<u8>>) {
        self.data.extend_from_slice(payload);
        while self.data.len() >= 3 && self.data[0] != 0xff {
            let len = 3 + ((usize::from(self.data[1] & 0x0f) << 8) | usize::from(self.data[2]));
            if self.data.len() < len {
                break;
            }
            complete.push(self.data.drain(..len).collect());
        }
        if self.data.first() == Some(&0xff) {
            self.data.clear();
        }
    }
}

#[test]
fn pointer_completes_previous_section_before_starting_next() {
    let mut psi = Section::default();
    assert!(psi.push(true, &[0, 0, 0, 2, 8]).is_empty());
    assert_eq!(
        psi.push(true, &[1, 9, 2, 0, 1, 5, 255]),
        [vec![0, 0, 2, 8, 9], vec![2, 0, 1, 5]]
    );
}
