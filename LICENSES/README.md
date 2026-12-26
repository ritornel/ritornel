# Code and fonts under other licences

Ritornel is under the MIT licence (`../LICENSE`). A few files hold code adapted from other projects, and those parts stay under the licence they came with. Each file says so at its top, with the original's copyright lines.

| File | Adapted from | Licence |
|---|---|---|
| `apps/desktop/crates/ritornel-ui/src/elastic.rs` | WebKit's `ScrollingEffectsController` and `ScrollAnimationRubberBand` | BSD 2-Clause, in the file |
| `apps/desktop/src/lean.rs`, `balanced` | WebKit's `InlineContentBalancer` | BSD 2-Clause, in the file |
| `apps/desktop/src/input.rs` | Zed's GPUI example `input.rs` | Apache 2.0, `Apache-2.0.txt` |

The desktop app also bundles Inter Tight (Copyright 2022 The Inter Project Authors, [rsms/inter-tight](https://github.com/rsms/inter-tight)). Its licence text lives in [`../apps/desktop/fonts/OFL.txt`](../apps/desktop/fonts/OFL.txt):

| File | Font | Licence |
|---|---|---|
| `apps/desktop/fonts/InterTight-Medium.ttf` | Inter Tight (The Inter Project Authors) | SIL Open Font License 1.1, `../apps/desktop/fonts/OFL.txt` |
| `apps/desktop/fonts/InterTight-SemiBold.ttf` | Inter Tight (The Inter Project Authors) | SIL Open Font License 1.1, `../apps/desktop/fonts/OFL.txt` |

The crate `ritornel-crop` bundles the YuNet face detection model (Copyright 2020 Shiqi Yu). [`../crates/ritornel-crop/models/README.md`](../crates/ritornel-crop/models/README.md) says where it comes from and what it was trained on:

| File | Model | Licence |
|---|---|---|
| `crates/ritornel-crop/models/face_detection_yunet_2026may.onnx` | YuNet, from the OpenCV Model Zoo | MIT, [`../crates/ritornel-crop/models/LICENSE`](../crates/ritornel-crop/models/LICENSE) |

The desktop app's GPUI Linux backend, `gpui-pre-linux`, comes from [ritornel/gpui](https://github.com/ritornel/gpui), Ritornel's patched copy of the published crate, under Apache 2.0 like the rest of GPUI. It is a dependency, not code in this repository, and `deny.toml` checks its licence as any other's.

A file that takes code from elsewhere joins the adapted-code table above, and only code under MIT, Apache 2.0 or BSD may be taken. Fonts may be bundled under the SIL Open Font License 1.1.
