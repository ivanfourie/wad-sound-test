use anyhow::{Context, Result};
use byteorder::{LittleEndian, ReadBytesExt};
use clap::Parser;
use rodio::{
    OutputStream, Sink,
    source::UniformSourceIterator,
    buffer::SamplesBuffer,
};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
};

#[derive(Parser, Debug)]
struct Opt {
    /// Path to DOOM or DOOM2 WAD
    wad: PathBuf,

    /// Optional. Immediately play this DS* lump name, for example "DSPISTOL"
    #[arg(short, long)]
    play: Option<String>,
}

/// WAD directory entry
#[derive(Debug, Clone)]
struct Lump {
    name: String,
    filepos: u32,
    size: u32,
}

#[derive(thiserror::Error, Debug)]
enum WadError {
    #[error("not a WAD file")]
    NotAWad,
    #[error("unsupported or corrupt DOOM sound lump: {0}")]
    BadDoomSound(String),
}

struct Wad {
    file: File,
    lumps: Vec<Lump>,
    // quick lookup by name
    map: HashMap<String, usize>,
}

impl Wad {
    fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut f = File::open(&path).with_context(|| format!("opening {:?}", path))?;

        // Header: 4 bytes ident, 4 bytes numlumps, 4 bytes infotableofs
        let mut ident = [0u8; 4];
        f.read_exact(&mut ident)?;
        let numlumps = read_u32(&mut f)?;
        let infoofs = read_u32(&mut f)?;

        if &ident != b"IWAD" && &ident != b"PWAD" {
            return Err(WadError::NotAWad.into());
        }

        // Read directory
        f.seek(SeekFrom::Start(infoofs as u64))?;
        let mut lumps = Vec::with_capacity(numlumps as usize);
        for _ in 0..numlumps {
            let filepos = read_u32(&mut f)?;
            let size = read_u32(&mut f)?;
            let mut name_bytes = [0u8; 8];
            f.read_exact(&mut name_bytes)?;
            let name = bytes_to_lump_name(&name_bytes);
            lumps.push(Lump { name, filepos, size });
        }

        let map = lumps
            .iter()
            .enumerate()
            .map(|(i, l)| (l.name.clone(), i))
            .collect();

        Ok(Self { file: f, lumps, map })
    }

    fn get_lump_bytes(&mut self, name: &str) -> Result<Vec<u8>> {
        let idx = self
            .map
            .get(&name.to_uppercase())
            .copied()
            .with_context(|| format!("lump {name} not found"))?;
        let l = &self.lumps[idx];
        self.file.seek(SeekFrom::Start(l.filepos as u64))?;
        let mut buf = vec![0u8; l.size as usize];
        self.file.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn list_ds(&self) -> Vec<&Lump> {
        self.lumps
            .iter()
            .filter(|l| l.name.starts_with("DS"))
            .collect()
    }
}

/// Decode a DOOM sfx lump into mono i16 samples and return (sample_rate_hz, pcm)
///
/// DOOM sound lumps have a DMX header. DoomGeneric processes them as:
///   - read samplerate (u16 LE) and declared length (u32 LE) at bytes 0..8
///   - then "skip 16 from start and 16 from end" and also skip 8 more before data
///     which yields a final data start at offset 24, and usable length = declared_len - 32
/// This decoder mirrors that trimming and converts 8 bit unsigned PCM to i16 with a little headroom.
fn decode_doom_sound(name: &str, bytes: &[u8]) -> Result<(u32, Vec<i16>)> {
    // Quick header sanity
    if bytes.len() < 8 || bytes[0] != 0x03 || bytes[1] != 0x00 {
        anyhow::bail!("unsupported or corrupt DOOM sound lump: {name}");
    }

    let samplerate = u16::from_le_bytes([bytes[2], bytes[3]]) as u32;
    let declared_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;

    // DMX drops very short sounds
    if declared_len <= 48 {
        anyhow::bail!("unsupported or corrupt DOOM sound lump: {name}");
    }

    // Trim like DoomGeneric
    let start = 24usize;      // 16 + 8
    let end_guard = 16usize;
    if bytes.len() <= start + end_guard {
        anyhow::bail!("unsupported or corrupt DOOM sound lump: {name}");
    }

    // Usable payload equals declared_len minus the 32 bytes DMX ignores
    let mut usable = declared_len.saturating_sub(8);
    // Clamp by what actually exists after trimming the tail
    let max_len = bytes.len() - start - end_guard;
    if usable > max_len { usable = max_len; }

    let src = &bytes[start .. start + usable];

    // Convert 8 bit unsigned [0..255] to i16. 128 maps to 0. Add a little headroom to reduce clipping when mixing.
    let pcm: Vec<i16> = src.iter().map(|&u| {
        let centered = u as i32 - 128;
        let s = centered * 256;
        (s * 4 / 5) as i16
    }).collect();

    // Guard broken rates. Most sfx are 11025 Hz
    let sr = if (4_000..=48_000).contains(&samplerate) { samplerate } else { 11_025 };

    Ok((sr, pcm))
}

/// Apply short linear fades at the beginning and end of a PCM buffer.
///
/// Doom sound effects often start/stop abruptly. When converted directly,
/// this can produce a sharp "click" because the waveform suddenly jumps
/// from zero to a nonzero value (or vice versa). A very short fade-in and
/// fade-out smooths that discontinuity and makes playback cleaner.
///
/// - Fade-in length: ~3 ms, at least 8 samples
/// - Fade-out length: ~5 ms, at least 8 samples
/// - Both fades are clamped to the buffer length (so they don't exceed
///   the sample count for very short sounds).
///
/// The fade factor `g` linearly ramps the amplitude from 0 → 1 at the start,
/// and from 1 → 0 at the end.
///
/// # Arguments
/// * `pcm` - mutable slice of i16 samples (mono or one channel of stereo)
/// * `sample_rate` - sample rate in Hz, used to compute fade lengths
fn apply_fades(pcm: &mut [i16], sample_rate: u32) {
    if pcm.is_empty() { return; }
    
    // Convert milliseconds to sample counts
    let n_in  = (((sample_rate as u64) * 3) / 1000) as usize; // 3 ms
    let n_out = (((sample_rate as u64) * 5) / 1000) as usize; // 5 ms
    
    // Clamp to at least 8 samples, but not longer than the clip itself
    let n_in  = n_in.max(8).min(pcm.len());
    let n_out = n_out.max(8).min(pcm.len());

    // Apply linear fade-in
    for i in 0..n_in {
        let g = i as f32 / n_in as f32;
        pcm[i] = (pcm[i] as f32 * g) as i16;
    }

    // Apply linear fade-out
    for i in 0..n_out {
        let g = 1.0 - (i as f32 / n_out as f32);
        let idx = pcm.len() - 1 - i;
        pcm[idx] = (pcm[idx] as f32 * g) as i16;
    }
}

/// Resample every sound to a single device format (mono, 44.1 kHz).
/// Rodio mixes all appended sources in the sink, so keeping one format avoids per-source resamplers.
fn to_mono_44k1(sr: u32, pcm: Vec<i16>) -> UniformSourceIterator<SamplesBuffer<i16>, i16> {
    let mono = SamplesBuffer::new(1, sr, pcm);
    UniformSourceIterator::new(mono, 1, 44_100)
}

fn main() -> Result<()> {
    let opt = Opt::parse();
    let mut wad = Wad::open(&opt.wad)?;

    // Audio output stream
    let (_stream, stream_handle) = OutputStream::try_default()?;
    let sink = Sink::try_new(&stream_handle)?;
    sink.play(); // ensure not paused

    // Build a stable list of DS names so we do not hold borrows into `wad` while seeking and reading
    let ds: Vec<String> = wad
        .list_ds()
        .into_iter()
        .map(|l| l.name.clone())
        .collect();

    if ds.is_empty() {
        println!("No DS* sound lumps found.");
        return Ok(());
    }

    println!("Found {} sound lumps:", ds.len());
    for (i, l) in ds.iter().enumerate() {
        println!("{:3}: {}", i, l);
    }
    println!();
    println!("Type an index to play. You can type several separated by spaces. Enter to quit.");

    use std::io::{stdin, stdout, Write};
    loop {
        print!("> ");
        stdout().flush().ok();
        let mut line = String::new();
        if stdin().read_line(&mut line).is_err() {
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        let mut any = false;
        
        // Allow multiple indices per line
        for tok in line.split_whitespace() {
            if let Ok(idx) = tok.parse::<usize>() {
                if let Some(name) = ds.get(idx) {
                    any = true;

                    match wad.get_lump_bytes(name) {
                        Ok(bytes) => {
                            match decode_doom_sound(name, &bytes) {
                                Ok((sr, mut pcm)) => {
                                    eprintln!("PLAY {}  sr={}  frames={}", name, sr, pcm.len());
                                    apply_fades(&mut pcm, sr);
                                    // move pcm into the normalized source (mono, 44.1k)
                                    let norm = to_mono_44k1(sr, pcm);

                                    // play sound
                                    sink.append(norm);
                                }
                                Err(e) => eprintln!("decode error for {}: {e}", name),
                            }
                        }
                        Err(e) => eprintln!("read error for {}: {e}", name),
                    }
                }
            }
        }
        
        // Small hotkey: "b" generates a test tone through the same code path as sfx
        if line == "b" {
            let sr = 44_100u32;
            let frames = (sr as f32 * 0.6) as usize;
            let mut tone = vec![0i16; frames];
            for n in 0..frames {
                let t = n as f32 / sr as f32;
                tone[n] = ((t * 2.0 * std::f32::consts::PI * 660.0).sin() * 20000.0) as i16;
            }
            // play directly on the sink:
            let direct = SamplesBuffer::new(1, sr, tone);
            sink.append(direct);
            eprintln!("[beep]");
            continue;
        }
        if any {
            // println!("Playing. New sounds will mix over the current playback.");
        }
        sink.play();
    }

    // Let any queued sounds finish
    sink.sleep_until_end();
    Ok(())
}

/// Helpers
fn read_u32<R: Read>(r: &mut R) -> Result<u32> {
    Ok(r.read_u32::<LittleEndian>()?)
}

fn bytes_to_lump_name(bytes: &[u8; 8]) -> String {
    // Lump names are 8 bytes, often null padded. Uppercase is conventional.
    let s = bytes
        .iter()
        .take_while(|b| **b != 0)
        .map(|&b| b as char)
        .collect::<String>();
    s.to_uppercase()
}
