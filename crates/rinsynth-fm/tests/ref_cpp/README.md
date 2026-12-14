# msfa reference harness

`main.cpp` is a minimal renderer built on the actual msfa DX7 emulation
sources (Apache-2.0, Copyright 2012 Google / Pascal Gauthier). It
replicates `Dx7Note::init`/`compute` (standard tuning, no MTS/MPE/
portamento/controllers) directly on `Env`, `PitchEnv`, `Lfo`, `Freqlut`,
`Sin`, `Exp2` and `FmCore`, reads a packed 128-byte voice, and writes
the dexed-staged f32 output.

Build (needs the msfa sources, e.g. a dexed checkout):

```sh
MSFA_SRC=/path/to/dexed/source/msfa ./build.sh        # → /tmp/msfa_ref/
```

`tests/golden_dx7.rs` drives it and compares windowed RMS (±1 dB bound)
against `Dx7Engine`; it skips when `/tmp/msfa_ref/msfa_ref` is missing.
