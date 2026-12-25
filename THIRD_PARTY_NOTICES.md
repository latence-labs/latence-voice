# Third-Party Notices

`latence-voice` is dual-licensed under MIT or Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`). It includes and links against third-party open-source components governed by their respective licenses below.

---

## RNNoise Architecture and Pretrained Weights (BSD-3-Clause)

The neural network architecture, feature-extraction pipeline, DSP helper routines, and pretrained quantized model weights in `crates/latence-voice-dsp/src/weights.rnn` (87,521 bytes) are derived from:

- **RNNoise** — Xiph.Org Foundation (`https://github.com/xiph/rnnoise`)
- **nnnoiseless** — `jneem/nnnoiseless` (`https://github.com/jneem/nnnoiseless`)

Files derived in part from RNNoise / nnnoiseless include `crates/latence-voice-dsp/src/features.rs`, `pitch.rs`, `rnn.rs`, `util.rs`, and `weights.rnn`.

### BSD-3-Clause License Notice

Copyright (c) 2017, Mozilla / Xiph.Org Foundation and contributors
All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.
3. Neither the name of the copyright holder nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

---

## Rust Crate Dependencies

| Crate | Version (Cargo.lock) | License | Role |
|---|---|---|---|
| `realfft` | `3.5.1` | `MIT OR Apache-2.0` | Pre-planned real-to-complex / complex-to-real FFT (`latence-voice-dsp`) |
| `rustfft` | `6.4.1` | `MIT OR Apache-2.0` | Underlying FFT backend for `realfft` |
| `windows` (`windows-rs`) | `0.61.3` | `MIT OR Apache-2.0` | Windows Core Audio, `IDeviceTopology`, Registry, and Security bindings (`latence-voice-cli`) |
| `serde` | `1.0.230` | `MIT OR Apache-2.0` | Backup snapshot serialization (`latence-voice-cli`) |
| `serde_json` | `1.0.157` | `MIT OR Apache-2.0` | JSON rollback snapshot storage (`latence-voice-cli`) |

Full transitive dependency licensing is recorded in `Cargo.lock`.
