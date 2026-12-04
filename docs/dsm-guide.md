# Synology DSM 7 Installation & User Guide

## 1. Install via Container Manager (Docker Compose)

1. Copy `packaging/docker-compose.yml` to a folder on your NAS.
2. Adjust volume mounts (`/volume1:/volume1`, `./data/index:/data/index`) if needed.
3. Start the container with `docker compose up -d` and open `http://<nas-ip>:8742`.

---

## 2. Install via Community Package Source (`cpan.zip`)

1. Sign in to Synology DSM (`7.0` or newer) and open **Package Center**.
2. Click **Settings** (top-right) and open the **Package Sources** tab.
3. Click **Add** and enter:
   - **Name**: `cpan.zip`
   - **Location**: `https://cpan.zip`
4. Click **OK**, select the **Community** tab in the left sidebar, and install **SynDirStat**.

---

## 3. Manual SPK Installation

For offline NAS systems or manual installation:

1. Download the appropriate `.spk` from [https://cpan.zip](https://cpan.zip):
   - **Universal (x86_64 + ARM64)**: `syn-dirstat-all-2.0.0.spk`
   - **Intel / AMD 64-bit**: `syn-dirstat-x86_64-2.0.0.spk`
   - **ARM 64-bit**: `syn-dirstat-arm64-2.0.0.spk`
2. Open DSM **Package Center** and click **Manual Install**.
3. Select the downloaded `.spk` file and complete the wizard.

---

## 4. Shared Folder Permissions on DSM 7

DSM 7 runs third-party packages as an unprivileged internal user (`syn-dirstat`). If a scan reports skipped folders under **Inaccessible folders** on the Overview tab:

1. Open **Control Panel** -> **Shared Folder**.
2. Select the shared folder and click **Edit** -> **Permissions**.
3. Change the dropdown from *Local users* to **System internal user**.
4. Grant **Read only** (for scanning and duplicate detection) or **Read/Write** (if using duplicate remediation on that share) to `syn-dirstat` and click **Save**.

---

## 5. Data Safety & LAN Access

- **Safe Defaults**: Scans and duplicate checks are strictly read-only. Remediation defaults to `dry_run = true`, defaults live cleanup to `#recycle` quarantine, blocks DSM `@*` and `#snapshot` paths, and always retains at least one readable copy in every duplicate group.
- **Access Password**: SynDirStat listens on port `8742`. Open **Settings** -> **Access** inside SynDirStat to set a PBKDF2-SHA256 access password.
- **Local Index**: All scans, treemaps, hash caches, and SQLite audit logs stay locally on your NAS.
