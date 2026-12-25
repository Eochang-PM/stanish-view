#![forbid(unsafe_code)]
//! Zero-dependency GitHub Releases update checker and self-updater.
//!
//! All network and process work runs strictly on background threads spawned by
//! `app.rs` (AGENTS.md invariant #1: 0% idle CPU, non-blocking UI thread).
//!
//! To enable automatic updates once your GitHub repository is created, either:
//! 1. Set [`GITHUB_OWNER`] below (and rebuild), or
//! 2. Set `update_repo = "owner/repo"` in `config.toml`.

use std::path::{Path, PathBuf};

/// GitHub repository owner.
pub const GITHUB_OWNER: &str = "Eochang-PM";

/// GitHub repository name.
pub const GITHUB_REPO: &str = "stanish-view";

const fn resolve_current_version() -> &'static str {
    match option_env!("STANISH_RELEASE_VERSION") {
        Some(v) => {
            if !v.is_empty() {
                v
            } else {
                env!("CARGO_PKG_VERSION")
            }
        }
        None => env!("CARGO_PKG_VERSION"),
    }
}

/// Compile-time application version (release tag version in CI builds, or `Cargo.toml` locally).
pub const CURRENT_VERSION: &str = resolve_current_version();

/// Parsed `major.minor.patch` semantic version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

/// How the running binary was installed, used to pick the matching update asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMode {
    /// Installed via Inno Setup (`unins000.exe` present next to the EXE).
    Installer,
    /// Standalone portable executable.
    Portable,
}

/// One downloadable release artifact from GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
}

/// Metadata for a newer GitHub Release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub title: String,
    pub body: String,
    pub html_url: String,
    pub installer_asset: Option<ReleaseAsset>,
    pub portable_asset: Option<ReleaseAsset>,
    pub checksum_url: Option<String>,
}

/// Result of checking GitHub Releases for a newer version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    /// Neither [`GITHUB_OWNER`] nor `config.update_repo` is configured yet.
    NotConfigured,
    /// Running version is already equal to or newer than the latest release.
    UpToDate { latest_tag: String },
    /// A newer release is available.
    Available(Box<ReleaseInfo>),
}

/// Result of downloading and starting an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateApplyOutcome {
    /// Installer or portable swapper has been launched; app should exit cleanly.
    RestartPending,
    /// No direct binary asset was found; opened the release page in the browser.
    OpenedReleasePage,
}

/// Resolves `"owner/repo"` from `override_repo` (in `config.toml`) or the
/// compile-time [`GITHUB_OWNER`] / [`GITHUB_REPO`] constants.
/// Returns `None` when still unconfigured (dummy state).
pub fn effective_repo(override_repo: Option<&str>) -> Option<String> {
    if let Some(raw) = override_repo {
        let trimmed = raw.trim();
        if is_valid_owner_repo(trimmed) {
            return Some(trimmed.to_owned());
        }
    }
    let owner = GITHUB_OWNER.trim();
    let repo = GITHUB_REPO.trim();
    if !owner.is_empty() && !repo.is_empty() {
        let combined = format!("{owner}/{repo}");
        if is_valid_owner_repo(&combined) {
            return Some(combined);
        }
    }
    None
}

fn is_valid_owner_repo(value: &str) -> bool {
    let Some((owner, repo)) = value.split_once('/') else {
        return false;
    };
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return false;
    }
    owner
        .chars()
        .chain(repo.chars())
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Parses `"v1.2.3"`, `"1.2.3"`, or `"v1.2.3-rc.1"` into [`SemVer`].
pub fn parse_semver(tag: &str) -> Option<SemVer> {
    let stripped = tag.trim().trim_start_matches(['v', 'V']);
    let core = stripped.split(['-', '+']).next().unwrap_or(stripped);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreReleaseId {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PreReleaseId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNumeric(_)) => std::cmp::Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => std::cmp::Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreReleaseId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FullSemVer {
    core: SemVer,
    pre: Vec<PreReleaseId>,
}

impl Ord for FullSemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match self.core.cmp(&other.core) {
            std::cmp::Ordering::Equal => match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            },
            ord => ord,
        }
    }
}

impl PartialOrd for FullSemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_full_semver(tag: &str) -> Option<FullSemVer> {
    let core = parse_semver(tag)?;
    let stripped = tag.trim().trim_start_matches(['v', 'V']);
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    let pre = match without_build.split_once('-') {
        Some((_, pre_str)) if !pre_str.is_empty() => pre_str
            .split('.')
            .map(|id| match id.parse::<u64>() {
                Ok(n) => PreReleaseId::Numeric(n),
                Err(_) => PreReleaseId::AlphaNumeric(id.to_ascii_lowercase()),
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(FullSemVer { core, pre })
}

/// Returns `true` strictly when `latest` is newer than `current` under SemVer 2.0
/// (including pre-releases such as `0.1.0-alpha.1` < `0.1.0-alpha.2` < `0.1.0-beta.1` < `0.1.0`).
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_full_semver(current), parse_full_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Detects whether the current executable lives in an Inno Setup install folder.
pub fn detect_install_mode(current_exe: &Path) -> InstallMode {
    if let Some(dir) = current_exe.parent() {
        if dir.join("unins000.exe").exists() {
            return InstallMode::Installer;
        }
    }
    InstallMode::Portable
}

/// Resolves the enclosing macOS `.app` bundle path when `current_exe` is
/// `<Bundle>.app/Contents/MacOS/<binary>`, rejecting read-only AppTranslocation
/// paths where in-place replacement is impossible.
pub fn detect_macos_app_bundle(current_exe: &Path) -> Option<PathBuf> {
    if current_exe.to_string_lossy().contains("AppTranslocation") {
        return None;
    }
    let macos_dir = current_exe.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let app_bundle = contents_dir.parent()?;
    let name = app_bundle.file_name().and_then(|n| n.to_str())?;
    name.ends_with(".app").then(|| app_bundle.to_path_buf())
}

/// Parses the lowercase 64-char hex digest from `/usr/bin/shasum -a 256` output.
pub fn parse_shasum_output(stdout: &str) -> Option<String> {
    let hash = stdout.split_whitespace().next()?;
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
}

/// Looks up the expected lowercase hex SHA-256 for `filename` inside a standard
/// `SHA256SUMS.txt` (`<hash>  <filename>` or `<hash> *<filename>`).
pub fn lookup_sha256_in_sums(sums_text: &str, filename: &str) -> Option<String> {
    let target = filename.to_ascii_lowercase();
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let rest = parts.next()?;
        let entry_name = rest.trim_start_matches('*').to_ascii_lowercase();
        if entry_name == target && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Parses the line-oriented key=value payload emitted by the Windows helper script.
pub fn parse_release_payload(payload: &str) -> Result<ReleaseInfo, String> {
    let mut tag_name = String::new();
    let mut title = String::new();
    let mut html_url = String::new();
    let mut installer_name = String::new();
    let mut installer_url = String::new();
    let mut portable_name = String::new();
    let mut portable_url = String::new();
    let mut checksum_url = String::new();
    let mut body_b64 = String::new();

    for line in payload.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let val = val.trim();
        match key.trim() {
            "TAG" => tag_name = val.to_owned(),
            "TITLE" => title = val.to_owned(),
            "HTML_URL" => html_url = val.to_owned(),
            "INSTALLER_NAME" => installer_name = val.to_owned(),
            "INSTALLER_URL" => installer_url = val.to_owned(),
            "PORTABLE_NAME" => portable_name = val.to_owned(),
            "PORTABLE_URL" => portable_url = val.to_owned(),
            "CHECKSUM_URL" => checksum_url = val.to_owned(),
            "BODY_B64" => body_b64 = val.to_owned(),
            _ => {}
        }
    }

    if tag_name.is_empty() {
        return Err("GitHub release response did not contain a tag name".to_owned());
    }
    let version = tag_name.trim_start_matches(['v', 'V']).to_owned();
    let body = if body_b64.is_empty() {
        String::new()
    } else {
        decode_base64_utf8(&body_b64).unwrap_or_default()
    };

    let installer_asset = if !installer_name.is_empty() && !installer_url.is_empty() {
        Some(ReleaseAsset {
            name: installer_name,
            download_url: installer_url,
        })
    } else {
        None
    };
    let portable_asset = if !portable_name.is_empty() && !portable_url.is_empty() {
        Some(ReleaseAsset {
            name: portable_name,
            download_url: portable_url,
        })
    } else {
        None
    };

    Ok(ReleaseInfo {
        tag_name,
        version,
        title,
        body,
        html_url,
        installer_asset,
        portable_asset,
        checksum_url: (!checksum_url.is_empty()).then_some(checksum_url),
    })
}

/// Minimal zero-dependency RFC 4648 base64 decoder for UTF-8 release notes.
pub fn decode_base64_utf8(input: &str) -> Result<String, String> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !cleaned.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_owned());
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for chunk in cleaned.as_chunks::<4>().0 {
        let a = val(chunk[0]).ok_or_else(|| "invalid base64 byte".to_owned())?;
        let b = val(chunk[1]).ok_or_else(|| "invalid base64 byte".to_owned())?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2]).ok_or_else(|| "invalid base64 byte".to_owned())?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]).ok_or_else(|| "invalid base64 byte".to_owned())?;
                out.push((c << 6) | d);
            }
        }
    }
    String::from_utf8(out).map_err(|e| format!("invalid UTF-8 in release notes: {e}"))
}

/// Checks GitHub Releases for the latest release of `repo` (`"owner/repo"`).
/// Call only from a background thread.
pub fn check_latest_release(repo: Option<&str>) -> Result<UpdateCheckOutcome, String> {
    let Some(repo) = repo else {
        return Ok(UpdateCheckOutcome::NotConfigured);
    };
    if !is_valid_owner_repo(repo) {
        return Err(format!("invalid update_repo format: {repo}"));
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let api_url = format!("https://api.github.com/repos/{repo}/releases?per_page=10");
        let user_agent = format!("StAnishView/{CURRENT_VERSION}");
        let script = r#"
$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$headers = @{ 'User-Agent' = $env:SVS_UA; 'Accept' = 'application/vnd.github+json' }
$raw = Invoke-RestMethod -Uri $env:SVS_URL -Headers $headers -TimeoutSec 15
$rels = @($raw | ForEach-Object { $_ })
$rel = $rels | Where-Object { $null -ne $_ -and (-not [bool]$_.draft) } | Select-Object -First 1
if (-not $rel) {
  "NO_RELEASE=1"
  exit 0
}
$inst = $rel.assets | Where-Object { $_.name -match 'Setup.*\.exe$' } | Select-Object -First 1
$port = $rel.assets | Where-Object { $_.name -match 'portable.*\.zip$' } | Select-Object -First 1
$sums = $rel.assets | Where-Object { $_.name -ieq 'SHA256SUMS.txt' } | Select-Object -First 1
$bodyText = if ($null -ne $rel.body) { [string]$rel.body } else { '' }
$bodyB64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($bodyText))
"TAG=$($rel.tag_name)"
"TITLE=$($rel.name)"
"HTML_URL=$($rel.html_url)"
"INSTALLER_NAME=$(if ($inst) { $inst.name } else { '' })"
"INSTALLER_URL=$(if ($inst) { $inst.browser_download_url } else { '' })"
"PORTABLE_NAME=$(if ($port) { $port.name } else { '' })"
"PORTABLE_URL=$(if ($port) { $port.browser_download_url } else { '' })"
"CHECKSUM_URL=$(if ($sums) { $sums.browser_download_url } else { '' })"
"BODY_B64=$bodyB64"
"#;

        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("SVS_URL", &api_url)
            .env("SVS_UA", &user_agent)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("failed to run update check: {e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let msg = stderr.lines().next().unwrap_or("request failed").trim();
            return Err(format!("update check failed: {msg}"));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.lines().any(|line| line.trim() == "NO_RELEASE=1") {
            return Ok(UpdateCheckOutcome::UpToDate {
                latest_tag: format!("v{CURRENT_VERSION}"),
            });
        }
        let release = parse_release_payload(&stdout)?;
        if is_newer_version(CURRENT_VERSION, &release.tag_name) {
            Ok(UpdateCheckOutcome::Available(Box::new(release)))
        } else {
            Ok(UpdateCheckOutcome::UpToDate {
                latest_tag: release.tag_name,
            })
        }
    }

    #[cfg(target_os = "macos")]
    {
        let api_url = format!("https://api.github.com/repos/{repo}/releases?per_page=10");
        let user_agent = format!("StAnishView/{CURRENT_VERSION}");
        let output = std::process::Command::new("/usr/bin/curl")
            .args([
                "-fsSL",
                "--max-time",
                "15",
                "-H",
                &format!("User-Agent: {user_agent}"),
                "-H",
                "Accept: application/vnd.github+json",
                &api_url,
            ])
            .output()
            .map_err(|e| format!("failed to run curl for update check: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let msg = stderr.lines().next().unwrap_or("request failed").trim();
            return Err(format!("update check failed: {msg}"));
        }
        let releases: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|e| format!("invalid GitHub Releases JSON: {e}"))?;
        let Some(rel) = releases.as_array().and_then(|arr| {
            let non_draft: Vec<&serde_json::Value> = arr
                .iter()
                .filter(|r| !r["draft"].as_bool().unwrap_or(false))
                .collect();
            non_draft
                .iter()
                .copied()
                .filter_map(|r| {
                    let tag = r["tag_name"].as_str()?;
                    Some((parse_full_semver(tag)?, r))
                })
                .max_by(|(a, _), (b, _)| a.cmp(b))
                .map(|(_, r)| r)
                .or_else(|| non_draft.first().copied())
        }) else {
            return Ok(UpdateCheckOutcome::UpToDate {
                latest_tag: format!("v{CURRENT_VERSION}"),
            });
        };
        let tag_name = rel["tag_name"].as_str().unwrap_or_default().to_owned();
        if tag_name.is_empty() {
            return Ok(UpdateCheckOutcome::UpToDate {
                latest_tag: format!("v{CURRENT_VERSION}"),
            });
        }
        let version = tag_name.trim_start_matches(['v', 'V']).to_owned();
        let title = rel["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&tag_name)
            .to_owned();
        let body = rel["body"].as_str().unwrap_or_default().to_owned();
        let html_url = rel["html_url"].as_str().unwrap_or_default().to_owned();
        let mut dmg_asset = None;
        let mut checksum_url = None;
        if let Some(assets) = rel["assets"].as_array() {
            for asset in assets {
                let name = asset["name"].as_str().unwrap_or_default();
                let url = asset["browser_download_url"].as_str().unwrap_or_default();
                if name.ends_with(".dmg") && dmg_asset.is_none() {
                    dmg_asset = Some(ReleaseAsset {
                        name: name.to_owned(),
                        download_url: url.to_owned(),
                    });
                } else if name.eq_ignore_ascii_case("SHA256SUMS.txt") {
                    checksum_url = Some(url.to_owned());
                }
            }
        }
        let release = ReleaseInfo {
            tag_name: tag_name.clone(),
            version,
            title,
            body,
            html_url,
            installer_asset: dmg_asset,
            portable_asset: None,
            checksum_url,
        };
        if is_newer_version(CURRENT_VERSION, &tag_name) {
            Ok(UpdateCheckOutcome::Available(Box::new(release)))
        } else {
            Ok(UpdateCheckOutcome::UpToDate {
                latest_tag: tag_name,
            })
        }
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = repo;
        Err("in-app updates are currently supported on Windows and macOS".to_owned())
    }
}

/// Downloads the matching release asset, verifies SHA-256 when `SHA256SUMS.txt`
/// is provided, and launches the silent installer or portable swapper.
/// Call only from a background thread.
pub fn download_and_apply_update(
    release: &ReleaseInfo,
    mode: InstallMode,
    current_exe: &Path,
) -> Result<UpdateApplyOutcome, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let chosen = match mode {
            InstallMode::Installer => release
                .installer_asset
                .as_ref()
                .or(release.portable_asset.as_ref()),
            InstallMode::Portable => release
                .portable_asset
                .as_ref()
                .or(release.installer_asset.as_ref()),
        };

        let Some(asset) = chosen else {
            if !release.html_url.is_empty() {
                let _ = std::process::Command::new("cmd.exe")
                    .args(["/C", "start", "", &release.html_url])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
                return Ok(UpdateApplyOutcome::OpenedReleasePage);
            }
            return Err("no downloadable Windows asset found in this release".to_owned());
        };

        let work_dir = make_update_temp_dir(&release.version)?;
        let asset_path = work_dir.join(&asset.name);

        run_curl_download(&asset.download_url, &asset_path)?;

        // Verify SHA-256 against SHA256SUMS.txt when available in the release.
        if let Some(ref sums_url) = release.checksum_url {
            let sums_path = work_dir.join("SHA256SUMS.txt");
            run_curl_download(sums_url, &sums_path)?;
            let sums_text = std::fs::read_to_string(&sums_path)
                .map_err(|e| format!("failed to read SHA256SUMS.txt: {e}"))?;
            if let Some(expected) = lookup_sha256_in_sums(&sums_text, &asset.name) {
                let actual = compute_file_sha256_windows(&asset_path)?;
                if actual != expected {
                    let _ = std::fs::remove_file(&asset_path);
                    return Err(format!(
                        "SHA-256 verification failed for {} (expected {expected}, got {actual})",
                        asset.name
                    ));
                }
            }
        }

        let lower_name = asset.name.to_ascii_lowercase();
        if lower_name.ends_with(".exe") {
            std::process::Command::new(&asset_path)
                .args(["/SILENT", "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"])
                .spawn()
                .map_err(|e| format!("failed to launch installer: {e}"))?;
            return Ok(UpdateApplyOutcome::RestartPending);
        }

        if lower_name.ends_with(".zip") {
            let extract_dir = work_dir.join("extracted");
            std::fs::create_dir_all(&extract_dir)
                .map_err(|e| format!("failed to create extract dir: {e}"))?;
            let expand = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Expand-Archive -LiteralPath $env:SVS_ZIP -DestinationPath $env:SVS_DST -Force",
                ])
                .env("SVS_ZIP", &asset_path)
                .env("SVS_DST", &extract_dir)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| format!("failed to extract update zip: {e}"))?;
            if !expand.status.success() {
                return Err(format!(
                    "failed to extract update zip: {}",
                    String::from_utf8_lossy(&expand.stderr).trim()
                ));
            }
            let new_exe = find_exe_recursive(&extract_dir, "stanish-view.exe")
                .ok_or_else(|| "stanish-view.exe not found inside update zip".to_owned())?;
            launch_portable_swap_script(&work_dir, &new_exe, current_exe)?;
            return Ok(UpdateApplyOutcome::RestartPending);
        }

        Err(format!("unsupported update asset type: {}", asset.name))
    }

    #[cfg(target_os = "macos")]
    {
        let _ = mode;
        let Some(asset) = release
            .installer_asset
            .as_ref()
            .filter(|a| !a.download_url.is_empty())
        else {
            if !release.html_url.is_empty() {
                std::process::Command::new("/usr/bin/open")
                    .arg(&release.html_url)
                    .spawn()
                    .map_err(|e| format!("failed to open release URL: {e}"))?;
                return Ok(UpdateApplyOutcome::OpenedReleasePage);
            }
            return Err("no downloadable macOS asset found in this release".to_owned());
        };

        let work_dir = make_update_temp_dir(&release.version)?;
        let dmg_path = work_dir.join(&asset.name);
        run_curl_download_macos(&asset.download_url, &dmg_path)?;

        // Verify SHA-256 against SHA256SUMS.txt when available in the release.
        if let Some(ref sums_url) = release.checksum_url {
            let sums_path = work_dir.join("SHA256SUMS.txt");
            run_curl_download_macos(sums_url, &sums_path)?;
            let sums_text = std::fs::read_to_string(&sums_path)
                .map_err(|e| format!("failed to read SHA256SUMS.txt: {e}"))?;
            if let Some(expected) = lookup_sha256_in_sums(&sums_text, &asset.name) {
                let actual = compute_file_sha256_macos(&dmg_path)?;
                if actual != expected {
                    let _ = std::fs::remove_file(&dmg_path);
                    return Err(format!(
                        "SHA-256 verification failed for {} (expected {expected}, got {actual})",
                        asset.name
                    ));
                }
            }
        }

        if let Some(app_bundle) =
            detect_macos_app_bundle(current_exe).filter(|b| is_parent_dir_writable(b))
        {
            launch_macos_dmg_swap_script(&work_dir, &dmg_path, &app_bundle)?;
            return Ok(UpdateApplyOutcome::RestartPending);
        }

        // Fallback when not running from a writable .app bundle (e.g. AppTranslocation,
        // non-admin /Applications, or cargo target dir): mount and open the verified DMG.
        let _ = std::process::Command::new("/usr/bin/xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(&dmg_path)
            .output();
        std::process::Command::new("/usr/bin/open")
            .arg(&dmg_path)
            .spawn()
            .map_err(|e| format!("failed to open downloaded DMG: {e}"))?;
        Ok(UpdateApplyOutcome::OpenedReleasePage)
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = (release, mode, current_exe);
        Err("in-app updates are currently supported on Windows and macOS".to_owned())
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn make_update_temp_dir(version: &str) -> Result<PathBuf, String> {
    let safe_ver: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir = std::env::temp_dir().join(format!(
        "stanish-view-update-{safe_ver}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("failed to create temp update dir: {e}"))?;
    Ok(dir)
}

#[cfg(target_os = "macos")]
fn run_curl_download_macos(url: &str, dest: &Path) -> Result<(), String> {
    let output = std::process::Command::new("/usr/bin/curl")
        .args([
            "-fSL",
            "--retry",
            "2",
            "--connect-timeout",
            "20",
            "--max-time",
            "300",
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .output()
        .map_err(|e| format!("failed to run /usr/bin/curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.lines().last().unwrap_or("download failed").trim();
        return Err(format!("download failed: {msg}"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn compute_file_sha256_macos(path: &Path) -> Result<String, String> {
    let output = std::process::Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .map_err(|e| format!("failed to run /usr/bin/shasum: {e}"))?;
    if !output.status.success() {
        return Err("failed to compute SHA-256".to_owned());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_shasum_output(&stdout)
        .ok_or_else(|| format!("unexpected shasum output: {}", stdout.trim()))
}

#[cfg(target_os = "macos")]
fn is_parent_dir_writable(app_bundle: &Path) -> bool {
    let Some(parent) = app_bundle.parent() else {
        return false;
    };
    let probe = parent.join(format!(".stanish-update-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(target_os = "macos")]
fn launch_macos_dmg_swap_script(
    work_dir: &Path,
    dmg_path: &Path,
    app_bundle: &Path,
) -> Result<(), String> {
    let script_path = work_dir.join("apply_update.sh");
    let script = r#"#!/bin/sh
set -eu
PID="$SVS_PID"
DMG="$SVS_DMG"
APP="$SVS_APP"
WORKDIR="$SVS_WORKDIR"

# Wait for the running app process to exit cleanly (up to 60s).
i=0
while /bin/kill -0 "$PID" 2>/dev/null; do
  i=$((i + 1))
  if [ "$i" -ge 120 ]; then
    break
  fi
  /bin/sleep 0.5
done

TMP_BASE="${TMPDIR:-/tmp}"
MOUNT_DIR=$(/usr/bin/mktemp -d "${TMP_BASE%/}/stanish-dmg.XXXXXX")
cleanup() {
  /usr/bin/hdiutil detach "$MOUNT_DIR" -quiet 2>/dev/null || /usr/bin/hdiutil detach "$MOUNT_DIR" -force -quiet 2>/dev/null || true
  /bin/rmdir "$MOUNT_DIR" 2>/dev/null || true
  /bin/rm -rf "$WORKDIR" 2>/dev/null || true
}
trap cleanup EXIT

/usr/bin/hdiutil attach "$DMG" -nobrowse -readonly -noverify -mountpoint "$MOUNT_DIR" -quiet
SRC_APP="$MOUNT_DIR/StAnish View.app"
if [ ! -d "$SRC_APP" ]; then
  for candidate in "$MOUNT_DIR"/*.app; do
    if [ -d "$candidate" ]; then
      SRC_APP="$candidate"
      break
    fi
  done
fi
if [ ! -d "$SRC_APP" ]; then
  exit 1
fi

NEW_APP="${APP}.new"
BAK_APP="${APP}.bak"
/bin/rm -rf "$NEW_APP" "$BAK_APP"
/usr/bin/ditto "$SRC_APP" "$NEW_APP"
/usr/bin/xattr -dr com.apple.quarantine "$NEW_APP" 2>/dev/null || true
/bin/mv "$APP" "$BAK_APP"
if /bin/mv "$NEW_APP" "$APP"; then
  /bin/rm -rf "$BAK_APP"
else
  /bin/mv "$BAK_APP" "$APP" 2>/dev/null || true
  exit 1
fi

/usr/bin/open "$APP"
"#;
    std::fs::write(&script_path, script)
        .map_err(|e| format!("failed to write macOS update script: {e}"))?;
    std::process::Command::new("/bin/sh")
        .arg(&script_path)
        .env("SVS_PID", std::process::id().to_string())
        .env("SVS_DMG", dmg_path)
        .env("SVS_APP", app_bundle)
        .env("SVS_WORKDIR", work_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to start macOS update script: {e}"))?;
    Ok(())
}

#[cfg(windows)]
fn run_curl_download(url: &str, dest: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let output = std::process::Command::new("curl.exe")
        .args([
            "-fSL",
            "--retry",
            "2",
            "--connect-timeout",
            "20",
            "--max-time",
            "300",
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to run curl.exe: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.lines().last().unwrap_or("download failed").trim();
        return Err(format!("download failed: {msg}"));
    }
    Ok(())
}

#[cfg(windows)]
fn compute_file_sha256_windows(path: &Path) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-FileHash -LiteralPath $env:SVS_FILE -Algorithm SHA256).Hash.ToLowerInvariant()",
        ])
        .env("SVS_FILE", path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to compute SHA-256: {e}"))?;
    if !output.status.success() {
        return Err("failed to compute SHA-256".to_owned());
    }
    let hash = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if hash.len() != 64 {
        return Err(format!("unexpected SHA-256 output: {hash}"));
    }
    Ok(hash)
}

#[cfg(windows)]
fn find_exe_recursive(dir: &Path, target_lower: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_exe_recursive(&path, target_lower) {
                return Some(found);
            }
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.to_ascii_lowercase() == target_lower {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(windows)]
fn launch_portable_swap_script(
    work_dir: &Path,
    new_exe: &Path,
    current_exe: &Path,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let pid = std::process::id();
    let script_path = work_dir.join("apply_update.cmd");
    let script = format!(
        "@echo off\r\n\
         setlocal\r\n\
         :waitloop\r\n\
         tasklist /FI \"PID eq {pid}\" 2>NUL | find /I \"{pid}\" >NUL\r\n\
         if not errorlevel 1 (\r\n\
           ping -n 2 127.0.0.1 >NUL\r\n\
           goto waitloop\r\n\
         )\r\n\
         move /Y \"{}\" \"{}\" >NUL\r\n\
         start \"\" \"{}\"\r\n\
         del \"%~f0\" >NUL 2>&1\r\n",
        new_exe.display(),
        current_exe.display(),
        current_exe.display()
    );
    std::fs::write(&script_path, script)
        .map_err(|e| format!("failed to write portable update script: {e}"))?;
    std::process::Command::new("cmd.exe")
        .args(["/C"])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("failed to start portable update script: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_semver_handles_v_prefix_and_prerelease() {
        assert_eq!(
            parse_semver("v1.2.3"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3
            })
        );
        assert_eq!(
            parse_semver("0.10.2-beta.1"),
            Some(SemVer {
                major: 0,
                minor: 10,
                patch: 2
            })
        );
        assert_eq!(
            parse_semver("2.0"),
            Some(SemVer {
                major: 2,
                minor: 0,
                patch: 0
            })
        );
        assert_eq!(parse_semver("not-a-version"), None);
    }

    #[test]
    fn is_newer_version_compares_numeric_components() {
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.9.9", "0.10.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.2.1", "v0.2.0"));
    }

    #[test]
    fn is_newer_version_handles_prerelease_channels() {
        assert!(is_newer_version("0.1.0-alpha.1", "v0.1.0-alpha.2"));
        assert!(is_newer_version("0.1.0-alpha.2", "v0.1.0-alpha.10"));
        assert!(is_newer_version("0.1.0-alpha.2", "v0.1.0-beta.1"));
        assert!(is_newer_version("0.1.0-beta.1", "v0.1.0-rc.1"));
        assert!(is_newer_version("0.1.0-rc.1", "v0.1.0"));
        assert!(is_newer_version("0.1.0-alpha.1", "v0.1.0"));
        assert!(!is_newer_version("0.1.0", "v0.1.0-alpha.2"));
        assert!(!is_newer_version("0.1.0-alpha.2", "v0.1.0-alpha.2"));
        assert!(!is_newer_version("0.1.0-beta.1", "v0.1.0-alpha.9"));
    }

    #[test]
    fn effective_repo_handles_default_and_override() {
        let default_repo = Some("Eochang-PM/stanish-view".to_owned());
        assert_eq!(effective_repo(None), default_repo);
        assert_eq!(
            effective_repo(Some("acme-studio/stanish-view")),
            Some("acme-studio/stanish-view".to_owned())
        );
        assert_eq!(effective_repo(Some("invalid-no-slash")), default_repo);
        assert_eq!(effective_repo(Some("a/b/c")), default_repo);
    }

    #[test]
    fn lookup_sha256_matches_case_insensitively() {
        let hash = "a".repeat(64);
        let sums = format!("# comment\n{hash}  StAnishView-Setup-v0.2.0.exe\n");
        assert_eq!(
            lookup_sha256_in_sums(&sums, "stanishview-setup-v0.2.0.exe"),
            Some(hash)
        );
        assert_eq!(lookup_sha256_in_sums(&sums, "other.exe"), None);
    }

    #[test]
    fn parse_release_payload_decodes_notes_and_assets() {
        // "Hello\nWorld" in base64 = "SGVsbG8KV29ybGQ="
        let payload = "\
TAG=v0.2.0
TITLE=StAnish View v0.2.0
HTML_URL=https://example.invalid/releases/v0.2.0
INSTALLER_NAME=StAnishView-Setup-v0.2.0.exe
INSTALLER_URL=https://example.invalid/setup.exe
PORTABLE_NAME=StAnishView-v0.2.0-win64-portable.zip
PORTABLE_URL=https://example.invalid/portable.zip
CHECKSUM_URL=https://example.invalid/SHA256SUMS.txt
BODY_B64=SGVsbG8KV29ybGQ=
";
        let info = parse_release_payload(payload).unwrap();
        assert_eq!(info.tag_name, "v0.2.0");
        assert_eq!(info.version, "0.2.0");
        assert_eq!(info.body, "Hello\nWorld");
        assert_eq!(
            info.installer_asset.as_ref().map(|a| a.name.as_str()),
            Some("StAnishView-Setup-v0.2.0.exe")
        );
        assert_eq!(
            info.portable_asset.as_ref().map(|a| a.name.as_str()),
            Some("StAnishView-v0.2.0-win64-portable.zip")
        );
        assert!(info.checksum_url.is_some());
    }

    #[test]
    fn detect_macos_app_bundle_recognizes_bundle_and_rejects_translocation() {
        let exe = Path::new("/Applications/StAnish View.app/Contents/MacOS/stanish-view");
        assert_eq!(
            detect_macos_app_bundle(exe),
            Some(PathBuf::from("/Applications/StAnish View.app"))
        );
        let translocated = Path::new(
            "/private/var/folders/xx/T/AppTranslocation/ABCD/d/StAnish View.app/Contents/MacOS/stanish-view",
        );
        assert_eq!(detect_macos_app_bundle(translocated), None);
        let raw = Path::new("/Users/me/target/release/stanish-view");
        assert_eq!(detect_macos_app_bundle(raw), None);
    }

    #[test]
    fn parse_shasum_output_extracts_lowercase_digest() {
        let hash = "A1".repeat(32);
        let out = format!("{hash}  /tmp/StAnishView-v0.2.1-beta.1-macos-universal.dmg\n");
        assert_eq!(parse_shasum_output(&out), Some(hash.to_ascii_lowercase()));
        assert_eq!(parse_shasum_output("not-a-hash file.dmg"), None);
    }
}
