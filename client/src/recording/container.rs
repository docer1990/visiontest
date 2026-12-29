use super::{OperationStop, RecordingStop};
use anyhow::{Context, Result, bail, ensure};
use std::fs::File;
use std::io::{Cursor, Read};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

const MAX_ENTRIES: usize = 1_000_000;
const MAX_BOXES: usize = 10_000;

type Kind = [u8; 4];

struct Atom {
    kind: Kind,
    start: u64,
    end: u64,
    children: Vec<Atom>,
}

impl Atom {
    fn child(&self, kind: &Kind) -> Result<&Atom> {
        let mut matches = self.children.iter().filter(|a| &a.kind == kind);
        let child = matches.next().context("Missing recording box")?;
        ensure!(matches.next().is_none(), "Duplicate recording box");
        Ok(child)
    }

    fn len(&self) -> u64 {
        self.end - self.start
    }
}

struct Inspector<F> {
    read: F,
    boxes: usize,
    entries: usize,
}

#[derive(Debug)]
struct Incomplete;
impl std::fmt::Display for Incomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Truncated recording container")
    }
}
impl std::error::Error for Incomplete {}

pub(super) fn initialized(read: impl FnMut(u64, usize) -> Result<Vec<u8>>) -> Result<bool> {
    let mut inspector = Inspector {
        read,
        boxes: 0,
        entries: 0,
    };
    match inspector.ready() {
        Err(err) if err.is::<Incomplete>() => Ok(false),
        result => result,
    }
}

pub(super) fn validate(path: &Path, deadline: Instant) -> Result<()> {
    let file = File::open(path).context("Unable to read recording container")?;
    let size = file.metadata()?.len();
    let mut inspector = Inspector {
        read: |offset: u64, len: usize| {
            check_deadline(deadline)?;
            let mut data = vec![0; len];
            file.read_exact_at(&mut data, offset)?;
            Ok(data)
        },
        boxes: 0,
        entries: 0,
    };
    let root = inspector.tree(0, size, 0)?;
    let media: Vec<_> = root.iter().filter(|a| &a.kind == b"mdat").collect();
    let mut movies = root.iter().filter(|a| &a.kind == b"moov");
    let movie = movies
        .next()
        .context("Recording contains no nonempty video samples")?;
    ensure!(movies.next().is_none(), "Multiple recording movie boxes");
    let mut video = false;
    for track in movie.children.iter().filter(|a| &a.kind == b"trak") {
        video |= inspector.video(track, &media, deadline)?;
    }
    ensure!(video, "Recording contains no nonempty video samples");
    check_deadline(deadline)
}

fn check_deadline(deadline: Instant) -> Result<()> {
    ensure!(
        Instant::now() < deadline,
        RecordingStop(
            OperationStop::Timeout,
            "Recording inspection deadline exceeded"
        )
    );
    Ok(())
}

impl<F: FnMut(u64, usize) -> Result<Vec<u8>>> Inspector<F> {
    fn bytes(&mut self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let data = (self.read)(offset, len)?;
        ensure!(data.len() == len, Incomplete);
        Ok(data)
    }

    fn header(&mut self, at: u64, end: Option<u64>, top: bool) -> Result<Atom> {
        self.boxes += 1;
        ensure!(self.boxes <= MAX_BOXES, "Recording box limit exceeded");
        ensure!(
            end.is_none_or(|e| e - at >= 8),
            "Truncated recording box header"
        );
        let data = self.bytes(at, 8)?;
        let kind: Kind = data[4..].try_into()?;
        ensure!(
            !matches!(&kind, b"moof" | b"mvex" | b"traf"),
            "Unsupported fragmented recording"
        );
        let (header, size) = match word(&data) {
            0 if top && &kind == b"mdat" => (8, end.unwrap_or(u64::MAX) - at),
            1 => {
                ensure!(
                    end.is_none_or(|e| e - at >= 16),
                    "Truncated extended recording header"
                );
                (
                    16,
                    u64::from_be_bytes(
                        self.bytes(at.checked_add(8).context("Recording offset overflow")?, 8)?[..]
                            .try_into()?,
                    ),
                )
            }
            n => (8, n as u64),
        };
        ensure!(size >= header, "Invalid recording box size");
        let limit = at.checked_add(size).context("Recording offset overflow")?;
        ensure!(
            end.is_none_or(|e| limit <= e),
            "Recording box exceeds its parent"
        );
        if &kind == b"ftyp" {
            ensure!(
                size - header >= 8 && (size - header) % 4 == 0,
                "Invalid recording file type box"
            );
        }
        Ok(Atom {
            kind,
            start: at + header,
            end: limit,
            children: vec![],
        })
    }

    fn inspect(&mut self, atom: &mut Atom, depth: usize) -> Result<()> {
        ensure!(depth < 8, "Recording nesting limit exceeded");
        if matches!(
            &atom.kind,
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"dinf"
        ) {
            atom.children = self.tree(atom.start, atom.end, depth + 1)?;
        }
        Ok(())
    }

    fn tree(&mut self, mut at: u64, end: u64, depth: usize) -> Result<Vec<Atom>> {
        let mut result = Vec::new();
        while at < end {
            let mut atom = self.header(at, Some(end), depth == 0)?;
            self.inspect(&mut atom, depth)?;
            at = atom.end;
            result.push(atom);
        }
        Ok(result)
    }

    fn ready(&mut self) -> Result<bool> {
        let mut at = 0;
        let mut file_type = false;
        loop {
            let mut atom = self.header(at, None, true)?;
            if &atom.kind == b"mdat" {
                return Ok(file_type);
            }
            self.inspect(&mut atom, 0)?;
            file_type |= &atom.kind == b"ftyp";
            at = atom.end;
        }
    }

    fn video(&mut self, track: &Atom, media: &[&Atom], deadline: Instant) -> Result<bool> {
        let mdia = track.child(b"mdia")?;
        let handler = mdia.child(b"hdlr")?;
        ensure!(handler.len() >= 24, "Truncated recording handler");
        if self.bytes(handler.start + 8, 4)? != b"vide" {
            return Ok(false);
        }
        let info = mdia.child(b"minf")?;
        let tables = info.child(b"stbl")?;
        ensure!(
            !tables
                .children
                .iter()
                .any(|a| matches!(&a.kind, b"stz2" | b"senc" | b"saiz" | b"saio")),
            "Unsupported recording sample layout"
        );
        self.description(tables.child(b"stsd")?, info.child(b"dinf")?.child(b"dref")?)?;
        let mut offsets = tables
            .children
            .iter()
            .filter(|a| matches!(&a.kind, b"stco" | b"co64"));
        let offsets_box = offsets.next().context("Missing recording chunk offsets")?;
        ensure!(
            offsets.next().is_none(),
            "Duplicate recording chunk offsets"
        );
        let width = if &offsets_box.kind == b"co64" { 8 } else { 4 };
        let offsets = self.table(offsets_box, width)?;
        let sizes = self.table(tables.child(b"stsz")?, 4)?;
        let mappings = self.table(tables.child(b"stsc")?, 12)?;
        let mut index = 0;
        let mut count = 0;
        let mut previous = 0;
        let mut map = mappings.data.as_chunks::<12>().0.iter().peekable();
        for (i, chunk) in offsets.data.chunks_exact(width).enumerate() {
            check_deadline(deadline)?;
            if let Some(entry) = map.peek() {
                let first = word(*entry) as usize;
                ensure!(
                    first > previous && first <= offsets.count,
                    "Invalid recording chunk mapping"
                );
                if first == i + 1 {
                    count = word(&entry[4..]) as usize;
                    ensure!(
                        word(&entry[8..]) == 1,
                        "Invalid recording sample description index"
                    );
                    previous = first;
                    map.next();
                }
            }
            ensure!(
                count > 0 && count <= sizes.count - index,
                "Recording sample count mismatch"
            );
            let start = if width == 4 {
                word(chunk) as u64
            } else {
                u64::from_be_bytes(chunk.try_into()?)
            };
            let len = if sizes.constant != 0 {
                sizes.constant as u64 * count as u64
            } else {
                sizes.data[index * 4..(index + count) * 4]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|s| word(s) as u64)
                    .sum()
            };
            let end = start
                .checked_add(len)
                .context("Recording offset overflow")?;
            let position = media.partition_point(|a| a.start <= start);
            ensure!(
                position > 0 && end <= media[position - 1].end,
                "Recording video samples outside media data"
            );
            index += count;
        }
        ensure!(
            map.next().is_none() && index == sizes.count,
            "Recording sample count mismatch"
        );
        Ok(index > 0 && (sizes.constant != 0 || sizes.data.iter().any(|&b| b != 0)))
    }

    fn table(&mut self, atom: &Atom, width: usize) -> Result<Table> {
        let header = if &atom.kind == b"stsz" { 12 } else { 8 };
        ensure!(atom.len() >= header, "Truncated recording sample table");
        let data = self.bytes(atom.start, header as usize)?;
        ensure!(
            word(&data) == 0,
            "Unsupported recording sample table version"
        );
        let constant = if header == 12 { word(&data[4..]) } else { 0 };
        let count = word(&data[data.len() - 4..]) as usize;
        self.entries += count;
        ensure!(
            self.entries <= MAX_ENTRIES,
            "Recording sample table limit exceeded"
        );
        let len = if constant == 0 { count * width } else { 0 };
        ensure!(
            atom.len() - header == len as u64,
            "Recording sample table count mismatch"
        );
        Ok(Table {
            constant,
            count,
            data: self.bytes(atom.start + header, len)?,
        })
    }

    fn entry(&mut self, atom: &Atom) -> Result<Atom> {
        ensure!(
            atom.len() >= 16 && self.bytes(atom.start, 8)? == [0, 0, 0, 0, 0, 0, 0, 1],
            "Unsupported recording entry table"
        );
        let entry = self.header(atom.start + 8, Some(atom.end), false)?;
        ensure!(entry.end == atom.end, "Invalid recording entry count");
        Ok(entry)
    }

    fn description(&mut self, description: &Atom, reference: &Atom) -> Result<()> {
        let local = self.entry(reference)?;
        ensure!(
            matches!(&local.kind, b"url " | b"alis")
                && local.len() == 4
                && word(&self.bytes(local.start, 4)?) == 1,
            "Unsupported external recording data reference"
        );
        let entry = self.entry(description)?;
        ensure!(
            &entry.kind == b"avc1" && entry.len() >= 78,
            "Unsupported recording video format"
        );
        let visual = self.bytes(entry.start, 78)?;
        ensure!(
            visual[..10] == [0, 0, 0, 0, 0, 0, 0, 1, 0, 0]
                && visual[24..26] != [0, 0]
                && visual[26..28] != [0, 0]
                && visual[40..42] == [0, 1],
            "Invalid recording video description"
        );
        let mut at = entry.start + 78;
        let mut configured = false;
        while at < entry.end {
            if entry.end - at == 4 && word(&self.bytes(at, 4)?) == 0 {
                break;
            }
            let ext = self.header(at, Some(entry.end), false)?;
            ensure!(&ext.kind != b"sinf", "Unsupported protected recording");
            if &ext.kind == b"avcC" {
                ensure!(
                    !configured && ext.len() <= 1_048_576,
                    "Invalid AVC configuration"
                );
                validate_avc(&self.bytes(ext.start, ext.len() as usize)?)?;
                configured = true;
            }
            at = ext.end;
        }
        ensure!(configured, "Missing recording AVC configuration");
        Ok(())
    }
}

struct Table {
    count: usize,
    constant: u32,
    data: Vec<u8>,
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

fn validate_avc(bytes: &[u8]) -> Result<()> {
    let mut data = Cursor::new(bytes);
    let mut header = [0; 6];
    data.read_exact(&mut header)?;
    ensure!(
        header[0] == 1 && matches!(header[4], 0xfc | 0xfd | 0xff) && header[5] & 0xe0 == 0xe0,
        "Invalid recording AVC configuration"
    );
    fn sets(data: &mut Cursor<&[u8]>, n: u8, kind: u8) -> Result<()> {
        ensure!(n != 0, "Missing AVC parameter sets");
        for _ in 0..n {
            let mut size = [0; 2];
            data.read_exact(&mut size)?;
            let len = u16::from_be_bytes(size) as u64;
            let at = data.position();
            let mut b = [0];
            data.read_exact(&mut b)?;
            ensure!(
                len != 0 && at + len <= data.get_ref().len() as u64 && b[0] & 0x9f == kind,
                "Invalid AVC parameter set"
            );
            data.set_position(at + len);
        }
        Ok(())
    }
    sets(&mut data, header[5] & 31, 7)?;
    let mut count = [0];
    data.read_exact(&mut count)?;
    sets(&mut data, count[0], 8)?;
    if data.position() < bytes.len() as u64 {
        let mut profile = [0; 4];
        data.read_exact(&mut profile)?;
        ensure!(
            matches!(header[1], 100 | 110 | 122 | 144)
                && profile[0] & 0xfc == 0xfc
                && (0xf8..=0xfe).contains(&profile[1])
                && (0xf8..=0xfe).contains(&profile[2]),
            "Invalid AVC profile extension"
        );
        if profile[3] != 0 {
            sets(&mut data, profile[3], 13)?;
        }
    }
    if data.position() != bytes.len() as u64 {
        bail!("Trailing AVC data");
    }
    Ok(())
}
