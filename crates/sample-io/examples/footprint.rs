// SPDX-License-Identifier: AGPL-3.0-or-later
//! What a process whose mappings are locked (mlockall, as the instrument's plugin workers run) holds after opening a
//! large pack, checking one record and decoding blocks of it: VmLck and VmRSS from /proc/self/status (Linux).
//!   footprint gen DIR N     N stereo 48 kHz WAV files of 60 s of noise (they barely compress) into DIR
//!   footprint measure PACK  mlockall(MCL_CURRENT | MCL_FUTURE), then the pack's first record: open, check, decode
//! tools/mlock/footprint.sh runs both.
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use oscairn_sample_io::{pack::Decoder, Pack};
    use std::path::Path;

    let status = |when: &str| -> std::io::Result<()> {
        let text = std::fs::read_to_string("/proc/self/status")?;
        let lines: Vec<_> = text
            .lines()
            .filter(|l| l.starts_with("VmLck:") || l.starts_with("VmRSS:"))
            .collect();
        println!("{when}:  {}", lines.join("  "));
        Ok(())
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["gen", dir, n] => {
            let (rate, mut x) = (48000u32, 2463534242u32);
            for k in 0..n.parse::<u32>()? {
                let data = rate * 60 * 4;
                let mut wav = Vec::with_capacity(data as usize + 44);
                wav.extend(b"RIFF".iter().chain(&(36 + data).to_le_bytes()).chain(b"WAVEfmt "));
                // 16 bytes of format: PCM, 2 channels, the rate, bytes a second, 4 bytes a frame, 16 bits
                for word in [16, 1 | 2 << 16, rate, rate * 4, 4 | 16 << 16] {
                    wav.extend(word.to_le_bytes());
                }
                wav.extend(b"data".iter().chain(&data.to_le_bytes()));
                for _ in 0..data / 2 {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    wav.extend(&x.to_le_bytes()[2..]);
                }
                std::fs::write(Path::new(dir).join(format!("noise{k}.wav")), wav)?;
            }
        }
        ["measure", path] => {
            // SAFETY: no memory of ours is touched
            if unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            status("locked")?;
            let pack = Pack::open(Path::new(path))?;
            status("pack open")?;
            let (_, found) = pack.samples().next().ok_or("an empty pack")?;
            let record = found.check()?;
            let (blocks, mut decoder, mut frames) = (record.info().blocks, Decoder::new(), 0);
            for b in 0..blocks.min(64) {
                frames += record.decode_block(b, &mut decoder)?;
            }
            println!(
                "pack {path}: {} records, record 0: {blocks} blocks; decoded {frames} frames",
                pack.samples().count()
            );
            status("record read")?;
        }
        _ => return Err("usage: footprint gen DIR N | footprint measure PACK".into()),
    }
    Ok(())
}
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Linux only");
}
