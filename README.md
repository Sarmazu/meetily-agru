# Meetily-agru

Meetily-agru records meetings, transcribes audio locally, and generates summaries. You can use a local model for summaries or choose a cloud provider. Cloud summaries send the transcript to the selected provider.

## Install

Download the installer and `SHA256SUMS.txt` from [Meetily-agru Releases](https://github.com/Sarmazu/meetily-agru/releases).

| Platform | Installer |
| --- | --- |
| Windows x64 | MSI or NSIS (`-setup.exe`) |
| macOS Apple Silicon | DMG |
| Linux x64 | DEB or AppImage |

Meetily-agru 0.5.1 and later check this repository for signed updates. If you use an older release, install the new version manually. Back up your data before changing installer formats or switching from upstream Meetily. Both apps use the same application identifier and data location.

## What the fork adds on Windows

- Four CPU-only [GigaAM v3 ONNX models](https://huggingface.co/istupakov/gigaam-v3-onnx) for live transcription, audio import, and retranscription. Download them from the app's transcription settings.
- Recording prompts for Zoom Desktop, Windows notifications, and global recording shortcuts.

## Build and support

- [Build from source](docs/BUILDING.md)
- [Contribute](CONTRIBUTING.md)
- [Report a bug or request a feature](https://github.com/Sarmazu/meetily-agru/issues)

## Credits and license

Based on [Meetily v0.5.0 by Zackriya Solutions](https://github.com/Zackriya-Solutions/meetily/releases/tag/v0.5.0). See the [MIT license](LICENSE.md).

Thanks to the [whisper.cpp](https://github.com/ggerganov/whisper.cpp), [Screenpipe](https://github.com/mediar-ai/screenpipe), and [transcribe-rs](https://crates.io/crates/transcribe-rs) contributors. Thanks to NVIDIA for Parakeet, the GigaChat Team for GigaAM, and [istupakov](https://huggingface.co/istupakov) for ONNX conversions.
