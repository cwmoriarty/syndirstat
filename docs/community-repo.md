# Synology Community Package Repository

## 1. Repository Endpoints

Synology Package Center queries community package sources via HTTP `POST` and `GET`. The repository is served at `https://cpan.zip` via a Cloudflare Worker fronting GitHub Pages (`cwmoriarty/cwmoriarty`):

- **Package Source URL**: `https://cpan.zip`
- **Catalog JSON Feed**: `https://cpan.zip/packages.json`
- **Direct SPK Directory**: `https://cpan.zip/packages/syndirstat/`

---

## 2. Hardware Architecture Matrix

| Synology Architecture | Platform | Processor Families | SPK Package |
|---|---|---|---|
| `all` / `noarch` | Universal | All DSM 7.0+ x86_64 and ARM64 models | `syn-dirstat-all-3.1.0.spk` |
| `x86_64` | Intel / AMD 64-bit | Gemini Lake, Apollo Lake, Broadwell, Denverton, Ryzen V1000/R1000, EPYC | `syn-dirstat-x86_64-3.1.0.spk` |
| `arm64` | Realtek / ARM 64-bit | RTD1296, RTD1619B, Armada 37xx, Alpine | `syn-dirstat-arm64-3.1.0.spk` |

---

## 3. Build and Release Pipeline

1. `./scripts/build.sh` compiles the React + TypeScript UI in `web/`, embeds `web/dist` into `syndirstatd` via `crates/syndirstatd/build.rs`, cross-compiles stripped static Rust `musl` binaries (`syndirstatd` and `syndirstat-tui` for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`) via `cargo zigbuild`, ensures static LGPLv2.1 `ffmpeg` binaries via `scripts/build-ffmpeg.sh`, and fetches/verifies the bundled `MobileNetV3-Small` ONNX model (`build/models/mobilenetv3.onnx`) via `scripts/fetch-onnx-model.sh`.
2. `./scripts/package.sh` invokes `scripts/build_spk.py` (`tarfile.GNU_FORMAT`) to assemble `package.tgz` (binaries, `models/mobilenetv3.onnx`, and `THIRD_PARTY_LICENSES.txt`) and outer `.spk` archives with root tar ownership, `package` privilege configuration, lifecycle scripts (`preinst`, `postinst`, `preupgrade`, `postupgrade`, `preuninst`, `postuninst`, `start-stop-status`), and MD5 checksums.
3. `./scripts/update-repo.sh` computes MD5 and SHA256 digests and generates `packages.json`, `repository/packages.json`, `repository/package-index`, and `index.html`.
4. `./publish-to-github.sh` syncs the updated packages, catalog manifests, and source snapshot to the `cwmoriarty/cwmoriarty` distribution repository.
