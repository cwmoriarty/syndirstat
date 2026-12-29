# SynDirStat

Disk space visualizer and duplicate finder for Synology DSM 7 and Docker.

> **Source Code & Development Moved:** SynDirStat is now built from the shared [`cwmoriarty/dirstat`](https://github.com/cwmoriarty/dirstat) monorepo alongside **DirStat** (Windows XP–11), **FinderStat** (macOS), and **LinDirStat** (Linux). Please open issues and pull requests in [`cwmoriarty/dirstat`](https://github.com/cwmoriarty/dirstat/issues).

- **Website:** [dirstat.app](https://dirstat.app)
- **DSM Package Center Source:** [cpan.zip](https://cpan.zip)
- **Direct SPK Downloads:** [Releases](https://github.com/cwmoriarty/syndirstat/releases/latest)
- **Docker Image:** `ghcr.io/cwmoriarty/dirstat/syndirstat:latest`
- **Source Code & Issues:** [github.com/cwmoriarty/dirstat](https://github.com/cwmoriarty/dirstat)

## Install on Synology DSM 7

### Option 1: Package Center (`cpan.zip`)
1. Open **Package Center** -> **Settings** -> **Package Sources** -> **Add**.
2. Name: `cpan.zip` · Location: `https://cpan.zip`.
3. Install **SynDirStat** from the **Community** tab.

### Option 2: Manual SPK Upload
Download `syn-dirstat-all-4.0.0.spk` (Universal x86_64 + ARM64) from [Releases](https://github.com/cwmoriarty/syndirstat/releases/latest) and install via **Package Center -> Manual Install**.

### Option 3: Docker
```bash
docker run -d --name syndirstat -p 8742:8742 \
  -v /volume1:/volume1 -v syndirstat-data:/data/index \
  ghcr.io/cwmoriarty/dirstat/syndirstat:latest
```
