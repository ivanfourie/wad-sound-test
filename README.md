# DOOM WAD SFX Player (Experimental)

Tiny CLI tool to explore a DOOM WAD and play its DS* sound lumps.  
It lists every lump that starts with `DS`, decodes the DOOM DMX sound format, and plays it through Rodio.  

---

## What it does

- Opens an IWAD or PWAD
- Lists all `DS*` sound lumps
- Decodes the DOOM DMX SFX header to mono PCM
- Applies very short fades to avoid clicks
- Normalizes all playback to mono 44.1 kHz and mixes via a single `Sink`
- Lets you enter one or more indices to play, on demand
- Has a small test beep on the `b` hotkey

---

## How to run

```bash
# build
cargo build --release

# run
cargo run --release -- path/to/DOOM2.WAD
```

You will see a numbered list like:
```yaml
Found 123 sound lumps:
  0: DSPUNCH
  1: DSPISTOL
  2: DSSHOTGN
  ...
```
Prompt usage:
* Type 12 and press Enter to play index 12
* Type 3 7 9 to trigger several at once
* Type b to play a short 660 Hz test beep
* Press Enter on an empty line to quit

The program waits for the queue to drain and then exits