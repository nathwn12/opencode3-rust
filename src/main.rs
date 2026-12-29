use anyhow::{anyhow, bail, Context, Result};
use chrono::Local;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RELEASES_API: &str = "https://api.github.com/repos/anomalyco/opencode/releases?per_page=100";
const RELEASES_MAX_PAGES: u32 = 10;

fn releases_page_url(page: u32) -> String {
    format!("{}&page={}", RELEASES_API, page)
}
fn home_dir() -> PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(v) = env::var_os(key) {
            if !v.is_empty() {
                return PathBuf::from(v);
            }
        }
    }
    PathBuf::from(".")
}

fn default_root() -> PathBuf {
    home_dir().join(".config").join("opencode")
}

fn default_bin_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let scoop_bin = env::var_os("SCOOP")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("scoop"))
            .join("persist")
            .join("bun")
            .join("bin");
        if scoop_bin.exists() {
            return scoop_bin;
        }
    }
    home_dir().join(".local").join("bin")
}

fn exe_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{}.exe", base)
    } else {
        base.to_string()
    }
}

#[derive(Clone)]
struct Paths {
    root: PathBuf,
    plugins_dir: PathBuf,
    install_dir: PathBuf,
    state_dir: PathBuf,
    backups_dir: PathBuf,
    bin_dir: PathBuf,
}

impl Paths {
    fn from_env() -> Self {
        let root = env_or("OPENCODE3_ROOT", default_root());
        let install_dir = env_or(
            "OPENCODE3_INSTALL_DIR",
            root.join("tools").join("opencode-native"),
        );
        let state_dir = env_or(
            "OPENCODE3_STATE_DIR",
            root.join("tools").join("opencode3-wrapper").join("state"),
        );
        let backups_dir = env_or(
            "OPENCODE3_BACKUPS_DIR",
            root.join("tools").join("opencode-native-backups"),
        );
        let bin_dir = env_or("OPENCODE3_BIN_DIR", default_bin_dir());
        let plugins_dir = env_or("OPENCODE3_PLUGINS_DIR", root.join("plugins"));
        Paths {
            root,
            plugins_dir,
            install_dir,
            state_dir,
            backups_dir,
            bin_dir,
        }
    }
    fn native_exe(&self) -> PathBuf {
        self.install_dir.join(exe_name("opencode-native"))
    }
    fn bundled_exe(&self) -> PathBuf {
        self.install_dir.join(exe_name("opencode"))
    }
    fn bundled_version_file(&self) -> PathBuf {
        self.install_dir.join("opencode.version")
    }
    fn last_check_file(&self) -> PathBuf {
        self.state_dir.join("last-check.json")
    }
    fn lock_file(&self) -> PathBuf {
        self.state_dir.join("maintain.lock")
    }
    fn log_file(&self) -> PathBuf {
        self.state_dir.join("wrapper.log")
    }
    fn baseline_file(&self) -> PathBuf {
        self.state_dir.join("originals-baseline.json")
    }
    fn original_exe(&self) -> PathBuf {
        self.bin_dir.join(exe_name("opencode"))
    }
    fn original2_exe(&self) -> PathBuf {
        self.bin_dir.join(exe_name("opencode2"))
    }
    fn shim_exe(&self) -> PathBuf {
        self.bin_dir.join(exe_name("opencode3"))
    }
    fn shim_cmd(&self) -> PathBuf {
        self.bin_dir.join("opencode3.cmd")
    }
}

fn rpt_pass(msg: &str) -> String {
    format!("\u{2713} PASS   {}", msg)
}

fn rpt_warn(msg: &str) -> String {
    format!("! WARN   {}", msg)
}

fn rpt_fail(msg: &str) -> String {
    format!("\u{2717} FAIL   {}", msg)
}

fn rpt_healed(msg: &str) -> String {
    format!("\u{21bb} HEALED {}", msg)
}

fn polish_line(line: &str) -> String {
    if let Some(rest) = line.strip_prefix("PASS ") {
        return rpt_pass(rest);
    }
    if let Some(rest) = line.strip_prefix("WARN ") {
        return rpt_warn(rest);
    }
    if let Some(rest) = line.strip_prefix("FAIL ") {
        return rpt_fail(rest);
    }
    line.to_string()
}

fn field_row(label: &str, width: usize, value: &str) -> String {
    format!("{label:<width$}{value}")
}

fn env_or(key: &str, default: PathBuf) -> PathBuf {
    match env::var_os(key) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => default,
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_rfc3339() -> String {
    Local::now().to_rfc3339()
}

fn now_stamp() -> String {
    Local::now().format("%Y%m%d-%H%M%S").to_string()
}

fn ensure_state(paths: &Paths) -> Result<()> {
    fs::create_dir_all(&paths.state_dir)
        .with_context(|| format!("create state dir {}", paths.state_dir.display()))?;
    Ok(())
}

fn rotate_log_if_needed(paths: &Paths) -> bool {
    let log = paths.log_file();
    if let Ok(meta) = fs::metadata(&log) {
        if meta.len() > 2_000_000 {
            let old = paths.state_dir.join("wrapper.log.old");
            let _ = fs::remove_file(&old);
            return fs::rename(&log, &old).is_ok();
        }
    }
    false
}

fn log_file_only(paths: &Paths, msg: &str) {
    if ensure_state(paths).is_err() {
        return;
    }
    rotate_log_if_needed(paths);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log_file())
    {
        let _ = writeln!(f, "[{}] {}", now_rfc3339(), msg);
    }
}

fn log_line(paths: &Paths, msg: &str) {
    println!("{}", msg);
    log_file_only(paths, msg);
}

fn parse_version_from_output(text: &str) -> Option<semver::Version> {
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| c == '"' || c == '\'' || c == ',' || c == ';');
        if let Some(rest) = trimmed.strip_prefix('v') {
            if let Ok(v) = semver::Version::parse(rest) {
                return Some(v);
            }
        }
    }
    None
}

fn parse_version_str(text: &str) -> Option<semver::Version> {
    let t = text.trim().trim_start_matches('v');
    semver::Version::parse(t).ok()
}

fn select_latest(tags: &[String]) -> Option<(String, semver::Version)> {
    let mut best: Option<(String, semver::Version)> = None;
    for tag in tags {
        let Some(ver_str) = tag.strip_prefix("cli-rs-v") else {
            continue;
        };
        let Ok(ver) = semver::Version::parse(ver_str) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((_, cur)) => ver > *cur,
        };
        if replace {
            best = Some((ver_str.to_string(), ver));
        }
    }
    best
}

fn triple_for(os: &str, arch: &str, linux_abi: &str) -> Option<&'static str> {
    match (os, arch) {
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Some("aarch64-pc-windows-msvc"),
        ("linux", "x86_64") => {
            if linux_abi == "musl" {
                Some("x86_64-unknown-linux-musl")
            } else {
                Some("x86_64-unknown-linux-gnu")
            }
        }
        ("linux", "aarch64") => {
            if linux_abi == "musl" {
                Some("aarch64-unknown-linux-musl")
            } else {
                Some("aarch64-unknown-linux-gnu")
            }
        }
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        _ => None,
    }
}

fn platform_triple() -> Option<&'static str> {
    let linux_abi = if cfg!(target_env = "musl") {
        "musl"
    } else {
        "gnu"
    };
    triple_for(std::env::consts::OS, std::env::consts::ARCH, linux_abi)
}

fn asset_filename(version: &str) -> String {
    match platform_triple() {
        Some(triple) => format!("opencode-native-{}-{}.tar.gz", version, triple),
        None => format!("opencode-native-{}-unknown.tar.gz", version),
    }
}

fn pick_asset_name(names: &[String], version: &str) -> Option<String> {
    // 1:1 with upstream: only the exact platform asset ships. A near-miss
    // (baseline build, other arch) is a different binary — never substitute.
    let exact = asset_filename(version);
    names.iter().find(|n| *n == &exact).cloned()
}

fn is_stale(last_unix: Option<i64>, now: i64) -> bool {
    match last_unix {
        None => true,
        Some(last) => now - last >= 20 * 60 * 60,
    }
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect())
}

#[cfg(test)]
fn hash_hex_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

fn http_agent_with(
    connect: Duration,
    recv_response: Duration,
    recv_body: Duration,
    per_call: Duration,
) -> ureq::Agent {
    let config = ureq::config::Config::builder()
        .timeout_connect(Some(connect))
        .timeout_recv_response(Some(recv_response))
        .timeout_recv_body(Some(recv_body))
        .timeout_per_call(Some(per_call))
        .build();
    ureq::Agent::new_with_config(config)
}

fn http_agent() -> ureq::Agent {
    http_agent_with(
        Duration::from_secs(30),
        Duration::from_secs(180),
        Duration::from_secs(600),
        Duration::from_secs(900),
    )
}

fn github_token_from(primary: Option<String>, secondary: Option<String>) -> Option<String> {
    [primary, secondary]
        .into_iter()
        .flatten()
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

fn github_token() -> Option<String> {
    github_token_from(env::var("GITHUB_TOKEN").ok(), env::var("GH_TOKEN").ok())
}

fn wants_github_auth(url: &str) -> bool {
    url.starts_with("https://api.github.com/")
}

fn http_get_string(url: &str) -> Result<String> {
    http_get_string_with(&http_agent(), url)
}

fn http_get_string_with(agent: &ureq::Agent, url: &str) -> Result<String> {
    let mut req = agent.get(url).header("User-Agent", "opencode3-wrapper");
    let mut authenticated = false;
    if wants_github_auth(url) {
        if let Some(token) = github_token() {
            req = req.header("Authorization", format!("Bearer {}", token));
            authenticated = true;
        }
    }
    let mut resp = match req.call() {
        Ok(r) => r,
        Err(e) => {
            let hint = if wants_github_auth(url)
                && !authenticated
                && matches!(e, ureq::Error::StatusCode(403))
            {
                " (GitHub API rate limited; set GITHUB_TOKEN or GH_TOKEN to authenticate)"
            } else {
                ""
            };
            return Err(e).with_context(|| format!("GET {}{}", url, hint));
        }
    };
    let text = resp
        .body_mut()
        .read_to_string()
        .with_context(|| format!("read body {}", url))?;
    Ok(text)
}

fn http_download(url: &str, dest: &Path) -> Result<()> {
    http_download_with(&http_agent(), url, dest)
}

fn http_download_with(agent: &ureq::Agent, url: &str, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut req = agent.get(url).header("User-Agent", "opencode3-wrapper");
    if wants_github_auth(url) {
        if let Some(token) = github_token() {
            req = req.header("Authorization", format!("Bearer {}", token));
        }
    }
    let mut resp = req.call().with_context(|| format!("GET {}", url))?;
    let mut reader = resp.body_mut().as_reader();
    let mut file = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    std::io::copy(&mut reader, &mut file).with_context(|| format!("download {}", url))?;
    file.sync_all().ok();
    Ok(())
}

#[derive(Clone)]
struct ReleaseInfo {
    version_str: String,
    version: semver::Version,
    asset_name: String,
    asset_url: String,
    asset_digest: Option<String>,
    sha_url: Option<String>,
}

fn fetch_latest() -> Result<ReleaseInfo> {
    // Upstream ships frequent non-cli-rs releases, so cli-rs tags can fall
    // off the first API page. Walk pages (newest first) until a short page
    // ends the list, capped so a healthy API never loops unbounded.
    let mut all_items: Vec<Value> = Vec::new();
    for page in 1..=RELEASES_MAX_PAGES {
        let url = releases_page_url(page);
        let body = http_get_string(&url)?;
        let value: Value = serde_json::from_str(&body).context("parse releases json")?;
        let arr = value
            .as_array()
            .context("releases json is not an array")?
            .clone();
        let page_len = arr.len();
        all_items.extend(arr);
        if page_len < 100 {
            break;
        }
    }
    let mut tags: Vec<String> = Vec::new();
    for item in &all_items {
        if let Some(tag) = item.get("tag_name").and_then(|v| v.as_str()) {
            tags.push(tag.to_string());
        }
    }
    let (version_str, version) =
        select_latest(&tags).ok_or_else(|| anyhow!("no cli-rs-v release in API response"))?;
    let wanted_tag = format!("cli-rs-v{}", version_str);
    let release = all_items
        .iter()
        .find(|item| item.get("tag_name").and_then(|v| v.as_str()) == Some(wanted_tag.as_str()))
        .ok_or_else(|| anyhow!("release object for {} not found", wanted_tag))?;
    let assets = release
        .get("assets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let wanted = asset_filename(&version_str);
    let available: Vec<String> = assets
        .iter()
        .filter_map(|a| {
            a.get("name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .collect();
    let asset_name = pick_asset_name(&available, &version_str).ok_or_else(|| {
        anyhow!(
            "no asset for this platform in release (wanted {}); available: {}",
            wanted,
            available.join(", ")
        )
    })?;
    let asset = assets
        .iter()
        .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(asset_name.as_str()))
        .ok_or_else(|| anyhow!("asset {} not found in release", asset_name))?;
    let asset_url = asset
        .get("browser_download_url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("asset {} has no browser_download_url", asset_name))?
        .to_string();
    let asset_digest = asset.get("digest").and_then(|v| v.as_str()).map(|d| {
        d.strip_prefix("sha256:")
            .or_else(|| d.strip_prefix("SHA256:"))
            .unwrap_or(d)
            .to_lowercase()
    });
    let sha_url = assets
        .iter()
        .find(|a| {
            a.get("name")
                .and_then(|v| v.as_str())
                .map(|n| {
                    n.eq_ignore_ascii_case("SHA256SUMS")
                        || n.to_ascii_uppercase().contains("SHA256SUMS")
                })
                .unwrap_or(false)
        })
        .and_then(|a| a.get("browser_download_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Ok(ReleaseInfo {
        version_str,
        version,
        asset_name,
        asset_url,
        asset_digest,
        sha_url,
    })
}

fn verify_sha256(
    path: &Path,
    asset_name: &str,
    digest: &Option<String>,
    sums_content: &Option<String>,
) -> Result<String> {
    let actual = hash_file(path)?;
    let mut checked_any = false;
    if let Some(expected) = digest {
        if actual.eq_ignore_ascii_case(expected.trim()) {
            checked_any = true;
        } else {
            bail!(
                "sha256 mismatch for {}: api digest {} != file {}",
                asset_name,
                expected,
                actual
            );
        }
    }
    if let Some(sums) = sums_content {
        let mut found: Option<String> = None;
        for line in sums.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 && parts[1].trim_start_matches('*') == asset_name {
                found = Some(parts[0].trim().to_string());
            }
        }
        match found {
            Some(expected) => {
                if actual.eq_ignore_ascii_case(&expected) {
                    checked_any = true;
                } else {
                    bail!(
                        "sha256 mismatch for {}: SHA256SUMS {} != file {}",
                        asset_name,
                        expected,
                        actual
                    );
                }
            }
            None => bail!("SHA256SUMS has no line for {}", asset_name),
        }
    }
    if !checked_any {
        bail!("no hash evidence to verify {}", asset_name);
    }
    Ok(actual)
}

fn unpack_tar_gz(archive: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    let file = File::open(archive).with_context(|| format!("open {}", archive.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar_archive = tar::Archive::new(decoder);
    tar_archive
        .unpack(dest)
        .with_context(|| format!("unpack {} to {}", archive.display(), dest.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fn chmod_walk(dir: &Path) {
            let entries = match fs::read_dir(dir) {
                Ok(rd) => rd,
                Err(_) => return,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    chmod_walk(&path);
                } else if matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some("opencode-native") | Some("opencode")
                ) {
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o755));
                }
            }
        }
        chmod_walk(dest);
    }
    Ok(())
}

fn find_native_exe(root: &Path) -> Option<PathBuf> {
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s == "opencode-native" || s == "opencode-native.exe")
                .unwrap_or(false)
            {
                return Some(path);
            }
        }
    }
    None
}

fn copy_dir_contents(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_contents(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn run_version(exe: &Path) -> Option<(semver::Version, String)> {
    let output = Command::new(exe).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).to_string()
        + &String::from_utf8_lossy(&output.stderr);
    let version = parse_version_from_output(&text)?;
    Some((version, text.trim().to_string()))
}

fn installed_version(paths: &Paths) -> Option<semver::Version> {
    let exe = paths.native_exe();
    if exe.exists() {
        if let Some((v, _)) = run_version(&exe) {
            return Some(v);
        }
        if let Ok(text) = fs::read_to_string(paths.bundled_version_file()) {
            return parse_version_str(&text);
        }
        None
    } else {
        None
    }
}

fn native_runnable(paths: &Paths) -> bool {
    let exe = paths.native_exe();
    exe.exists() && run_version(&exe).is_some()
}

#[cfg(windows)]
fn native_running() -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq opencode-native.exe", "/NH"])
        .output();
    let Ok(output) = output else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout).to_lowercase();
    for line in text.lines() {
        if !line.contains("opencode-native.exe") {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() >= 2 && tokens[1].parse::<i64>().is_ok() {
            return true;
        }
        if line.split_whitespace().any(|t| t.parse::<i64>().is_ok()) {
            return true;
        }
    }
    false
}

#[cfg(not(windows))]
fn native_running() -> bool {
    // Linux truncates comm to 15 chars ("opencode-nativ"); try both names.
    for pat in ["opencode-native", "opencode-nativ"] {
        if let Ok(out) = Command::new("pgrep").args(["-x", pat]).output() {
            if out.status.success() {
                return true;
            }
        }
    }
    false
}

fn read_last_check(paths: &Paths) -> Option<i64> {
    let text = fs::read_to_string(paths.last_check_file()).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("unix").and_then(|v| v.as_i64())
}

fn stamp_last_check(paths: &Paths) -> Result<()> {
    ensure_state(paths)?;
    let obj = json!({
        "unix": now_unix(),
        "checkedAt": now_rfc3339()
    });
    fs::write(paths.last_check_file(), serde_json::to_string_pretty(&obj)?)
        .with_context(|| format!("write {}", paths.last_check_file().display()))?;
    Ok(())
}

fn originals_lines(paths: &Paths, create_baseline: bool) -> Vec<String> {
    let baseline_path = paths.baseline_file();
    let mut lines: Vec<String> = Vec::new();
    let exe1 = paths.original_exe();
    let exe2 = paths.original2_exe();
    let hash1 = if exe1.exists() {
        match hash_file(&exe1) {
            Ok(h) => Some(h),
            Err(e) => {
                lines.push(format!(
                    "WARN originals hash failed for {}: {}",
                    exe1.display(),
                    e
                ));
                None
            }
        }
    } else {
        lines.push(format!("WARN original missing: {}", exe1.display()));
        None
    };
    let hash2 = if exe2.exists() {
        match hash_file(&exe2) {
            Ok(h) => Some(h),
            Err(e) => {
                lines.push(format!(
                    "WARN originals hash failed for {}: {}",
                    exe2.display(),
                    e
                ));
                None
            }
        }
    } else {
        lines.push(format!("WARN original missing: {}", exe2.display()));
        None
    };
    if !baseline_path.exists() {
        if create_baseline {
            if let (Some(h1), Some(h2)) = (&hash1, &hash2) {
                if ensure_state(paths).is_ok() {
                    let obj = json!({
                        "opencodeHash": h1,
                        "opencode2Hash": h2,
                        "recordedAt": now_rfc3339()
                    });
                    match fs::write(
                        &baseline_path,
                        serde_json::to_string_pretty(&obj).unwrap_or_default(),
                    ) {
                        Ok(()) => lines.push(format!(
                            "WARN originals baseline created at {}",
                            baseline_path.display()
                        )),
                        Err(e) => {
                            lines.push(format!("WARN originals baseline write failed: {}", e))
                        }
                    }
                }
            }
        } else {
            lines.push(format!(
                "WARN originals baseline missing: {}",
                baseline_path.display()
            ));
        }
        return lines;
    }
    let text = match fs::read_to_string(&baseline_path) {
        Ok(t) => t,
        Err(e) => {
            lines.push(format!("WARN originals baseline unreadable: {}", e));
            return lines;
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            lines.push(format!("WARN originals baseline invalid json: {}", e));
            return lines;
        }
    };
    let base1 = value
        .get("opencodeHash")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let base2 = value
        .get("opencode2Hash")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match (&hash1, &hash2) {
        (Some(h1), Some(h2)) => {
            if h1.eq_ignore_ascii_case(base1) && h2.eq_ignore_ascii_case(base2) {
                lines.push(format!(
                    "PASS originals match baseline opencode={} opencode2={}",
                    h1, h2
                ));
            } else {
                lines.push(format!(
                    "WARN originals mismatch vs baseline opencode={} (baseline {}) opencode2={} (baseline {})",
                    h1, base1, h2, base2
                ));
            }
        }
        _ => lines.push("WARN originals check incomplete (see above)".to_string()),
    }
    lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaselineAction {
    Keep,
    Create,
    Mismatch,
    Unavailable,
}

fn baseline_action(
    current: Option<(&str, &str)>,
    baseline: Option<(&str, &str)>,
    baseline_exists: bool,
) -> BaselineAction {
    let Some(cur) = current else {
        return BaselineAction::Unavailable;
    };
    match baseline {
        Some(base) => {
            if base == cur {
                BaselineAction::Keep
            } else {
                BaselineAction::Mismatch
            }
        }
        None => {
            if baseline_exists {
                BaselineAction::Mismatch
            } else {
                BaselineAction::Create
            }
        }
    }
}

fn write_baseline(paths: &Paths, h1: &str, h2: &str) -> Result<(), String> {
    let obj = json!({"opencodeHash": h1, "opencode2Hash": h2, "recordedAt": now_rfc3339()});
    fs::write(
        paths.baseline_file(),
        serde_json::to_string_pretty(&obj).unwrap_or_default(),
    )
    .map_err(|e| e.to_string())
}

fn heal_originals_baseline_lines(paths: &Paths) -> Vec<String> {
    let h1 = hash_file(&paths.original_exe()).ok();
    let h2 = hash_file(&paths.original2_exe()).ok();
    let current = match (&h1, &h2) {
        (Some(a), Some(b)) => Some((a.as_str(), b.as_str())),
        _ => None,
    };
    let bp = paths.baseline_file();
    let exists = bp.exists();
    let parsed: Option<(String, String)> = if exists {
        fs::read_to_string(&bp)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .map(|v| {
                (
                    v.get("opencodeHash")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    v.get("opencode2Hash")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                )
            })
    } else {
        None
    };
    let baseline_ref = parsed.as_ref().map(|(a, b)| (a.as_str(), b.as_str()));
    let action = baseline_action(current, baseline_ref, exists);
    match action {
        BaselineAction::Keep | BaselineAction::Unavailable => Vec::new(),
        BaselineAction::Mismatch => vec![rpt_warn(&format!(
            "originals baseline mismatch; keeping existing baseline: {}",
            bp.display()
        ))],
        BaselineAction::Create => {
            let Some((a, b)) = current else {
                return Vec::new();
            };
            match write_baseline(paths, a, b) {
                Ok(()) => vec![rpt_healed(&format!(
                    "originals baseline created: {}",
                    bp.display()
                ))],
                Err(e) => vec![rpt_warn(&format!("originals baseline heal failed: {}", e))],
            }
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

/// Copy `src` to a fresh temp sibling and rename it over `dst`, so a symlink
/// or hardlink at `dst` is replaced instead of written through.
fn copy_file_atomic(src: &Path, dst: &Path) -> Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow!("no parent dir for {}", dst.display()))?;
    fs::create_dir_all(parent)?;
    let file_name = dst
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "shim".to_string());
    let tmp = parent.join(format!(".{}.tmp-{}", file_name, std::process::id()));
    let _ = fs::remove_file(&tmp);
    let result = (|| -> Result<()> {
        fs::copy(src, &tmp)
            .with_context(|| format!("copy {} to {}", src.display(), tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
        }
        fs::rename(&tmp, dst)
            .with_context(|| format!("rename {} to {}", tmp.display(), dst.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn heal_shim_lines(paths: &Paths) -> Vec<String> {
    if paths.shim_exe().exists() {
        return Vec::new();
    }
    let src = match env::current_exe() {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    if same_file(&src, &paths.shim_exe()) {
        return Vec::new();
    }
    if let Some(parent) = paths.shim_exe().parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return vec![rpt_warn(&format!(
                "shim heal failed (create {}): {}",
                parent.display(),
                e
            ))];
        }
    }
    match copy_file_atomic(&src, &paths.shim_exe()) {
        Ok(()) => vec![rpt_healed(&format!(
            "shim installed: {} -> {}",
            src.display(),
            paths.shim_exe().display()
        ))],
        Err(e) => vec![rpt_warn(&format!("shim heal failed: {}", e))],
    }
}

fn shim_lines(paths: &Paths) -> Vec<String> {
    let mut lines = Vec::new();
    if paths.shim_exe().exists() {
        lines.push(format!(
            "PASS shim exe present: {}",
            paths.shim_exe().display()
        ));
    } else {
        lines.push(format!(
            "WARN shim exe absent (pre-cutover expected): {}",
            paths.shim_exe().display()
        ));
    }
    if paths.shim_cmd().exists() {
        lines.push(format!(
            "WARN legacy shim present: {}",
            paths.shim_cmd().display()
        ));
    } else {
        lines.push(format!(
            "PASS legacy shim .cmd absent: {}",
            paths.shim_cmd().display()
        ));
    }
    lines
}

fn is_timestamp_prefixed(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 15 {
        return false;
    }
    bytes[..8].iter().all(|b| b.is_ascii_digit())
        && bytes[8] == b'-'
        && bytes[9..15].iter().all(|b| b.is_ascii_digit())
}

fn prune_backups(paths: &Paths) {
    let backups = &paths.backups_dir;
    if !backups.exists() {
        return;
    }
    let Ok(canonical_root) = fs::canonicalize(backups) else {
        return;
    };
    let Ok(entries) = fs::read_dir(backups) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if is_timestamp_prefixed(&name) {
            dirs.push(path);
        }
    }
    dirs.sort_by(|a, b| {
        let an = a.file_name().unwrap_or_default();
        let bn = b.file_name().unwrap_or_default();
        bn.cmp(an)
    });
    for victim in dirs.iter().skip(2) {
        let Ok(canonical_victim) = fs::canonicalize(victim) else {
            continue;
        };
        if canonical_victim.parent() != Some(canonical_root.as_path()) {
            continue;
        }
        let name_now = victim
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if !is_timestamp_prefixed(&name_now) {
            continue;
        }
        if fs::remove_dir_all(&canonical_victim).is_ok() {
            println!("pruned backup {}", canonical_victim.display());
        }
    }
}

fn staging_dir_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!(
        "staging-{}-{}-{}",
        std::process::id(),
        now_unix(),
        nanos % 1_000_000
    )
}

fn clean_dir(path: &Path) {
    if path.exists() {
        let _ = fs::remove_dir_all(path);
    }
}

fn parse_staging_name(name: &str) -> Option<(u32, i64)> {
    let rest = name.strip_prefix("staging-")?;
    let mut parts = rest.split('-');
    let pid_s = parts.next()?;
    let secs_s = parts.next()?;
    let micros_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    for p in [pid_s, secs_s, micros_s] {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let pid = pid_s.parse::<u32>().ok()?;
    let secs = secs_s.parse::<i64>().ok()?;
    micros_s.parse::<u64>().ok()?;
    Some((pid, secs))
}

fn prune_stale_staging(paths: &Paths) -> Vec<PathBuf> {
    let mut pruned: Vec<PathBuf> = Vec::new();
    let Ok(canonical_state) = fs::canonicalize(&paths.state_dir) else {
        return pruned;
    };
    let Ok(entries) = fs::read_dir(&paths.state_dir) else {
        return pruned;
    };
    let now = now_unix();
    let me = std::process::id();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        let Some((pid, secs)) = parse_staging_name(&name) else {
            continue;
        };
        if pid == me || now - secs < STAGING_STALE_SECS {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let Ok(canonical) = fs::canonicalize(&path) else {
            continue;
        };
        if canonical == canonical_state || canonical.parent() != Some(canonical_state.as_path()) {
            continue;
        }
        if fs::remove_dir_all(&canonical).is_ok() {
            log_line(paths, &format!("pruned stale staging {}", path.display()));
            pruned.push(path);
        }
    }
    pruned
}

fn new_lock_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

fn acquire_lock(paths: &Paths) -> Result<Option<String>> {
    ensure_state(paths)?;
    let lock_path = paths.lock_file();
    for attempt in 0..2 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut f) => {
                let token = new_lock_token();
                if let Err(e) = writeln!(f, "{} {} {}", std::process::id(), now_unix(), token) {
                    let _ = fs::remove_file(&lock_path);
                    return Err(e).context("write maintain lock");
                }
                return Ok(Some(token));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if attempt == 1 {
                    return Ok(None);
                }
                let mut stale = false;
                if let Ok(meta) = fs::metadata(&lock_path) {
                    if let Ok(modified) = meta.modified() {
                        if modified
                            .elapsed()
                            .map(|d| d.as_secs() > 2 * 60 * 60)
                            .unwrap_or(false)
                        {
                            stale = true;
                        }
                    }
                }
                if let Ok(text) = fs::read_to_string(&lock_path) {
                    let parts: Vec<&str> = text.split_whitespace().collect();
                    if parts.len() >= 2 {
                        if let Ok(secs) = parts[1].parse::<i64>() {
                            if now_unix() - secs > 2 * 60 * 60 {
                                stale = true;
                            }
                        }
                    }
                }
                if stale {
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
                return Ok(None);
            }
            Err(e) => return Err(e).context("acquire maintain lock"),
        }
    }
    Ok(None)
}

fn release_lock(paths: &Paths, token: &str) {
    let lock_path = paths.lock_file();
    let Ok(text) = fs::read_to_string(&lock_path) else {
        return;
    };
    if text.split_whitespace().nth(2) == Some(token) {
        let _ = fs::remove_file(&lock_path);
    }
}

fn download_and_verify(rel: &ReleaseInfo, staging_base: &Path) -> Result<String> {
    let asset_path = staging_base.join(&rel.asset_name);
    let sums_content: Option<String> = match &rel.sha_url {
        Some(url) => Some(http_get_string(url).context("download SHA256SUMS")?),
        None => None,
    };
    http_download(&rel.asset_url, &asset_path)
        .with_context(|| format!("download {}", rel.asset_url))?;
    let hash = verify_sha256(
        &asset_path,
        &rel.asset_name,
        &rel.asset_digest,
        &sums_content,
    )?;
    Ok(hash)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaintainStatus {
    Updated,
    UpToDate,
    Deferred,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateReport {
    Updated(semver::Version, semver::Version),
    UpToDate(semver::Version),
    Repaired(semver::Version),
    Installed(semver::Version),
    Unavailable,
    Deferred,
    Failed,
}

fn update_report(
    status: MaintainStatus,
    before: Option<&semver::Version>,
    after: Option<&semver::Version>,
) -> UpdateReport {
    match status {
        MaintainStatus::Failed => return UpdateReport::Failed,
        MaintainStatus::Deferred => return UpdateReport::Deferred,
        _ => {}
    }
    match (before, after) {
        (Some(b), Some(a)) if b == a => {
            if status == MaintainStatus::Updated {
                UpdateReport::Repaired(a.clone())
            } else {
                UpdateReport::UpToDate(a.clone())
            }
        }
        (Some(b), Some(a)) => UpdateReport::Updated(b.clone(), a.clone()),
        (None, Some(a)) => UpdateReport::Installed(a.clone()),
        _ => UpdateReport::Unavailable,
    }
}

const STAGING_STALE_SECS: i64 = 2 * 60 * 60;

fn is_cross_device_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    match e.raw_os_error() {
        #[cfg(windows)]
        Some(17) => true,
        #[cfg(unix)]
        Some(18) => true,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymlinkOutcome {
    Copied,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CopyOutcome {
    skipped_symlinks: usize,
}

/// Windows ERROR_PRIVILEGE_NOT_HELD (1314). Creating a symlink without
/// SeCreateSymbolicLinkPrivilege or Developer Mode fails with this code; no
/// Unix errno uses 1314, so the raw-code check is safe on every platform.
fn is_privilege_error(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(1314)
}

fn copy_symlink(from: &Path, to: &Path) -> Result<SymlinkOutcome> {
    copy_symlink_with(from, to, |target, link, is_dir| {
        #[cfg(unix)]
        {
            let _ = is_dir;
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            if is_dir {
                std::os::windows::fs::symlink_dir(target, link)
            } else {
                std::os::windows::fs::symlink_file(target, link)
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link, is_dir);
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "symlink unsupported",
            ))
        }
    })
}

fn copy_symlink_with<F>(from: &Path, to: &Path, link: F) -> Result<SymlinkOutcome>
where
    F: FnOnce(&Path, &Path, bool) -> std::io::Result<()>,
{
    let target = fs::read_link(from).with_context(|| format!("read link {}", from.display()))?;
    let is_dir = fs::metadata(from).map(|m| m.is_dir()).unwrap_or(false);
    match link(&target, to, is_dir) {
        Ok(()) => Ok(SymlinkOutcome::Copied),
        Err(e) if is_privilege_error(&e) => Ok(SymlinkOutcome::Skipped),
        Err(e) => {
            Err(e).with_context(|| format!("symlink {} -> {}", to.display(), target.display()))
        }
    }
}

fn copy_dir_tree(src: &Path, dst: &Path) -> Result<CopyOutcome> {
    let meta = fs::symlink_metadata(src).with_context(|| format!("stat {}", src.display()))?;
    if !meta.file_type().is_dir() {
        bail!("copy source is not a directory: {}", src.display());
    }
    fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
    let mut outcome = CopyOutcome::default();
    for entry in fs::read_dir(src).with_context(|| format!("read dir {}", src.display()))? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let emeta =
            fs::symlink_metadata(&from).with_context(|| format!("stat {}", from.display()))?;
        let ft = emeta.file_type();
        if ft.is_symlink() {
            if copy_symlink(&from, &to)? == SymlinkOutcome::Skipped {
                outcome.skipped_symlinks += 1;
            }
        } else if ft.is_dir() {
            outcome.skipped_symlinks += copy_dir_tree(&from, &to)?.skipped_symlinks;
        } else if ft.is_file() {
            fs::copy(&from, &to)
                .with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
            fs::set_permissions(&to, emeta.permissions())
                .with_context(|| format!("chmod {}", to.display()))?;
        }
    }
    fs::set_permissions(dst, meta.permissions())
        .with_context(|| format!("chmod {}", dst.display()))?;
    Ok(outcome)
}

fn copy_dir_atomic(src: &Path, dst: &Path) -> Result<CopyOutcome> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("no parent dir for {}", dst.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let file_name = dst
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "dir".to_string());
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{}",
        file_name,
        std::process::id(),
        stub_tmp_seq()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let result = (|| -> Result<CopyOutcome> {
        let outcome = copy_dir_tree(src, &tmp)?;
        fs::rename(&tmp, dst)
            .with_context(|| format!("rename {} to {}", tmp.display(), dst.display()))?;
        Ok(outcome)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

fn place_dir_with<R: FnMut(&Path, &Path) -> std::io::Result<()>>(
    src: &Path,
    dst: &Path,
    strict_src_removal: bool,
    rename: &mut R,
) -> Result<()> {
    place_dir_with_remover(src, dst, strict_src_removal, rename, &mut |p| {
        fs::remove_dir_all(p)
    })
}

fn place_dir_with_remover<R, D>(
    src: &Path,
    dst: &Path,
    strict_src_removal: bool,
    rename: &mut R,
    remove_src: &mut D,
) -> Result<()>
where
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
    D: FnMut(&Path) -> std::io::Result<()>,
{
    match rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if is_cross_device_error(&e) => {
            copy_dir_atomic(src, dst).with_context(|| {
                format!("cross-volume copy {} to {}", src.display(), dst.display())
            })?;
            match remove_src(src) {
                Ok(()) => Ok(()),
                Err(re) if strict_src_removal => Err(re).with_context(|| {
                    format!(
                        "remove source {} after copy to {}",
                        src.display(),
                        dst.display()
                    )
                }),
                Err(_) => Ok(()),
            }
        }
        Err(e) => Err(e).with_context(|| format!("rename {} to {}", src.display(), dst.display())),
    }
}

fn move_dir_with<R: FnMut(&Path, &Path) -> std::io::Result<()>>(
    src: &Path,
    dst: &Path,
    rename: &mut R,
) -> Result<()> {
    place_dir_with(src, dst, true, rename)
}

fn swap_into_install<F: FnMut() -> bool>(
    paths: &Paths,
    staging_base: &Path,
    swap_source: &Path,
    installed_label: &str,
    rel_version: &semver::Version,
    running: F,
) -> MaintainStatus {
    swap_into_install_with(
        paths,
        staging_base,
        swap_source,
        installed_label,
        rel_version,
        running,
        &mut |a, b| fs::rename(a, b),
        &mut |p| run_version(p),
    )
}

fn restore_backup<R: FnMut(&Path, &Path) -> std::io::Result<()>>(
    paths: &Paths,
    backup_path: &Option<PathBuf>,
    rename: &mut R,
) -> bool {
    let Some(backup) = backup_path else {
        return false;
    };
    match place_dir_with(backup, &paths.install_dir, false, rename) {
        Ok(()) => true,
        Err(e) => {
            log_line(
                paths,
                &format!(
                    "ERROR rollback restore from backup failed: {:#}; backup retained at {}",
                    e,
                    backup.display()
                ),
            );
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn swap_into_install_with<F, R, V>(
    paths: &Paths,
    staging_base: &Path,
    swap_source: &Path,
    installed_label: &str,
    rel_version: &semver::Version,
    mut running: F,
    rename: &mut R,
    version_probe: &mut V,
) -> MaintainStatus
where
    F: FnMut() -> bool,
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
    V: FnMut(&Path) -> Option<(semver::Version, String)>,
{
    // A native session may have started while the download was in flight.
    if running() {
        log_line(
            paths,
            "DEFERRED opencode-native process started during update; install left untouched",
        );
        clean_dir(staging_base);
        return MaintainStatus::Deferred;
    }
    let mut backup_path: Option<PathBuf> = None;
    if paths.install_dir.exists() {
        if let Err(e) = fs::create_dir_all(&paths.backups_dir) {
            log_line(paths, &format!("ERROR create backups dir failed: {}", e));
            clean_dir(staging_base);
            return MaintainStatus::Failed;
        }
        let mut candidate = paths.backups_dir.join(format!(
            "{}-v{}",
            now_stamp(),
            installed_label.trim_start_matches('v')
        ));
        if candidate.exists() {
            candidate = paths.backups_dir.join(format!(
                "{}-v{}-{}",
                now_stamp(),
                installed_label.trim_start_matches('v'),
                std::process::id()
            ));
        }
        if let Err(e) = move_dir_with(&paths.install_dir, &candidate, rename) {
            log_line(paths, &format!("ERROR backup move failed: {:#}", e));
            clean_dir(staging_base);
            return MaintainStatus::Failed;
        }
        backup_path = Some(candidate);
    }
    if let Err(e) = place_dir_with(swap_source, &paths.install_dir, false, rename) {
        log_line(paths, &format!("ERROR install move failed: {:#}", e));
        let rolled = restore_backup(paths, &backup_path, rename);
        log_line(
            paths,
            &format!("rollback after install move failure: {}", rolled),
        );
        clean_dir(staging_base);
        return MaintainStatus::Failed;
    }
    match version_probe(&paths.native_exe()) {
        Some((v, _)) if v == *rel_version => {}
        other => {
            log_line(
                paths,
                &format!(
                    "ERROR post-swap --version check failed: {:?}",
                    other.map(|(v, _)| v)
                ),
            );
            let failed_dir = staging_base.join("failed-install");
            if let Err(e) = place_dir_with(&paths.install_dir, &failed_dir, false, rename) {
                log_line(
                    paths,
                    &format!(
                        "ERROR move failed install to {} failed: {:#}",
                        failed_dir.display(),
                        e
                    ),
                );
            }
            let rolled = restore_backup(paths, &backup_path, rename);
            log_line(
                paths,
                &format!("rollback after post-swap failure: {}", rolled),
            );
            clean_dir(staging_base);
            return MaintainStatus::Failed;
        }
    }
    prune_backups(paths);
    clean_dir(staging_base);
    MaintainStatus::Updated
}

fn maintain_inner(paths: &Paths, prefetched: Option<ReleaseInfo>) -> MaintainStatus {
    maintain_inner_with(paths, prefetched, native_running)
}

fn maintain_inner_with<F: FnMut() -> bool>(
    paths: &Paths,
    prefetched: Option<ReleaseInfo>,
    mut running: F,
) -> MaintainStatus {
    prune_stale_staging(paths);
    for line in originals_lines(paths, true) {
        log_line(paths, &line);
    }
    let installed = installed_version(paths);
    let runnable = native_runnable(paths);
    let installed_label = installed
        .as_ref()
        .map(|v| format!("v{}", v))
        .unwrap_or_else(|| "none".to_string());
    let rel = match prefetched {
        Some(r) => r,
        None => match fetch_latest() {
            Ok(r) => r,
            Err(e) => {
                log_line(paths, &format!("ERROR maintain fetch latest failed: {}", e));
                return MaintainStatus::Failed;
            }
        },
    };
    log_line(
        paths,
        &format!(
            "maintain installed={} latest=v{} runnable={}",
            installed_label, rel.version_str, runnable
        ),
    );
    if runnable {
        if let Some(inst) = &installed {
            if *inst == rel.version {
                log_line(paths, "UP-TO-DATE");
                if let Err(e) = stamp_last_check(paths) {
                    log_line(paths, &format!("WARN stamp last-check failed: {}", e));
                }
                return MaintainStatus::UpToDate;
            }
        }
    }
    if running() {
        log_line(paths, "DEFERRED opencode-native process running");
        return MaintainStatus::Deferred;
    }
    for line in shim_lines(paths) {
        if line.starts_with("WARN") {
            log_line(
                paths,
                &format!(
                    "{} (maintain never writes the bin dir; use install-shim)",
                    line
                ),
            );
        }
    }
    let staging_base = paths.state_dir.join(staging_dir_name());
    if let Err(e) = fs::create_dir_all(&staging_base) {
        log_line(paths, &format!("ERROR create staging failed: {}", e));
        return MaintainStatus::Failed;
    }
    let asset_path = staging_base.join(&rel.asset_name);
    let hash = match download_and_verify(&rel, &staging_base) {
        Ok(h) => h,
        Err(e) => {
            log_line(paths, &format!("ERROR download/verify failed: {}", e));
            clean_dir(&staging_base);
            return MaintainStatus::Failed;
        }
    };
    let _ = asset_path;
    log_line(
        paths,
        &format!("verified sha256={} asset={}", hash, rel.asset_name),
    );
    let unpack_dir = staging_base.join("unpacked");
    if let Err(e) = unpack_tar_gz(&staging_base.join(&rel.asset_name), &unpack_dir) {
        log_line(paths, &format!("ERROR unpack failed: {}", e));
        clean_dir(&staging_base);
        return MaintainStatus::Failed;
    }
    let staged_exe = match find_native_exe(&unpack_dir) {
        Some(p) => p,
        None => {
            log_line(
                paths,
                "ERROR staged opencode-native.exe not found after unpack",
            );
            clean_dir(&staging_base);
            return MaintainStatus::Failed;
        }
    };
    match run_version(&staged_exe) {
        Some((v, _)) if v == rel.version => {}
        Some((v, _)) => {
            log_line(
                paths,
                &format!(
                    "ERROR staged --version v{} != latest v{}",
                    v, rel.version_str
                ),
            );
            clean_dir(&staging_base);
            return MaintainStatus::Failed;
        }
        None => {
            log_line(paths, "ERROR staged --version failed");
            clean_dir(&staging_base);
            return MaintainStatus::Failed;
        }
    }
    let swap_source: PathBuf = {
        let parent = staged_exe
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| unpack_dir.clone());
        if parent == unpack_dir {
            unpack_dir.clone()
        } else {
            let normalized = staging_base.join("normalized");
            if let Err(e) = copy_dir_contents(&parent, &normalized) {
                log_line(
                    paths,
                    &format!("ERROR normalize staged install failed: {}", e),
                );
                clean_dir(&staging_base);
                return MaintainStatus::Failed;
            }
            normalized
        }
    };
    let status = swap_into_install(
        paths,
        &staging_base,
        &swap_source,
        &installed_label,
        &rel.version,
        running,
    );
    if status == MaintainStatus::Updated {
        if let Err(e) = stamp_last_check(paths) {
            log_line(paths, &format!("WARN stamp last-check failed: {}", e));
        }
        clean_dir(&staging_base);
        if installed.as_ref() == Some(&rel.version) {
            log_line(
                paths,
                &format!("REPAIRED v{} (reinstalled)", rel.version_str),
            );
        } else {
            log_line(
                paths,
                &format!("UPDATED {} -> v{}", installed_label, rel.version_str),
            );
        }
    }
    status
}

fn run_maintain(paths: &Paths, prefetched: Option<ReleaseInfo>) -> MaintainStatus {
    if let Err(e) = ensure_state(paths) {
        eprintln!("ERROR {}", e);
        return MaintainStatus::Failed;
    }
    match acquire_lock(paths) {
        Ok(Some(token)) => {
            let status = maintain_inner(paths, prefetched);
            release_lock(paths, &token);
            status
        }
        Ok(None) => {
            log_line(paths, "DEFERRED maintain.lock held by another run");
            MaintainStatus::Deferred
        }
        Err(e) => {
            log_line(paths, &format!("ERROR maintain lock failed: {}", e));
            MaintainStatus::Failed
        }
    }
}

fn do_maintain(paths: &Paths) -> i32 {
    match run_maintain(paths, None) {
        MaintainStatus::Failed => 1,
        _ => 0,
    }
}

fn do_update(paths: &Paths, extra: &[String]) -> i32 {
    if !extra.is_empty() {
        eprintln!("usage: opencode3 update");
        return 2;
    }
    println!("opencode3 update");
    println!();
    let before = installed_version(paths);
    let rel = match fetch_latest() {
        Ok(r) => r,
        Err(e) => {
            println!("{}", rpt_fail(&format!("fetch latest failed: {}", e)));
            return 1;
        }
    };
    let before_label = match &before {
        Some(v) => format!("v{}", v),
        None => "none".to_string(),
    };
    println!("{}", field_row("installed:", 12, &before_label));
    println!(
        "{}",
        field_row("latest:", 12, &format!("v{}", rel.version_str))
    );
    println!("{}", field_row("asset:", 12, &rel.asset_name));
    println!();
    if native_running() {
        println!(
            "{}",
            rpt_warn("deferred: opencode-native is running; close it and re-run opencode3 update")
        );
        return 0;
    }
    let status = run_maintain(paths, Some(rel));
    let after = if status == MaintainStatus::Failed {
        None
    } else {
        installed_version(paths)
    };
    match update_report(status, before.as_ref(), after.as_ref()) {
        UpdateReport::Failed => {
            println!(
                "{}",
                rpt_fail(&format!(
                    "update failed; see {}",
                    paths.log_file().display()
                ))
            );
            1
        }
        UpdateReport::Deferred => {
            println!(
                "{}",
                rpt_warn("deferred: maintain did not run (lock held or opencode-native running); install unchanged; re-run opencode3 update")
            );
            0
        }
        UpdateReport::UpToDate(a) => {
            println!("{}", rpt_pass(&format!("up to date: v{}", a)));
            0
        }
        UpdateReport::Repaired(a) => {
            println!("{}", rpt_pass(&format!("repaired: reinstalled v{}", a)));
            0
        }
        UpdateReport::Updated(b, a) => {
            println!("{}", rpt_pass(&format!("updated: v{} -> v{}", b, a)));
            0
        }
        UpdateReport::Installed(a) => {
            println!("{}", rpt_pass(&format!("installed: v{}", a)));
            0
        }
        UpdateReport::Unavailable => {
            println!(
                "{}",
                rpt_warn("update finished but native version is unavailable")
            );
            0
        }
    }
}

fn check_status(
    installed: Option<&semver::Version>,
    runnable: bool,
    latest: &semver::Version,
) -> &'static str {
    match (installed, runnable) {
        (Some(v), true) if v == latest => "UP-TO-DATE",
        (Some(_), _) => "UPDATE AVAILABLE",
        (None, _) => "NOT INSTALLED",
    }
}

/// Stamp last-check.json only for UP-TO-DATE, so an available update is not
/// throttled for 20h. A stamp failure warns and never fails the check.
fn stamp_check_result(paths: &Paths, state: &str) -> Option<String> {
    if state != "UP-TO-DATE" {
        return None;
    }
    match stamp_last_check(paths) {
        Ok(()) => None,
        Err(e) => Some(rpt_warn(&format!("stamp last-check failed: {}", e))),
    }
}

fn do_check(paths: &Paths) -> i32 {
    if let Err(e) = ensure_state(paths) {
        eprintln!("ERROR {}", e);
        return 1;
    }
    println!("opencode3 check");
    println!();
    println!(
        "{}",
        field_row("install_dir:", 12, &paths.install_dir.display().to_string())
    );
    println!(
        "{}",
        field_row("state_dir:", 12, &paths.state_dir.display().to_string())
    );
    println!(
        "{}",
        field_row("backups_dir:", 12, &paths.backups_dir.display().to_string())
    );
    println!(
        "{}",
        field_row("bin_dir:", 12, &paths.bin_dir.display().to_string())
    );
    let installed = installed_version(paths);
    let runnable = native_runnable(paths);
    match &installed {
        Some(v) => println!(
            "{}",
            field_row("installed:", 12, &format!("v{} runnable={}", v, runnable))
        ),
        None => println!(
            "{}",
            field_row("installed:", 12, &format!("none runnable={}", runnable))
        ),
    }
    if paths.bundled_exe().exists() {
        println!(
            "{}",
            rpt_pass(&format!(
                "bundled sibling present: {}",
                paths.bundled_exe().display()
            ))
        );
    } else {
        println!(
            "{}",
            rpt_fail(&format!(
                "bundled sibling missing: {}",
                paths.bundled_exe().display()
            ))
        );
    }
    match fs::read_to_string(paths.bundled_version_file()) {
        Ok(t) => println!("bundled opencode.version: {}", t.trim()),
        Err(_) => println!(
            "{}",
            rpt_fail(&format!(
                "bundled opencode.version missing: {}",
                paths.bundled_version_file().display()
            ))
        ),
    }
    for line in bun_lines() {
        println!("{}", polish_line(&line));
    }
    for line in shim_lines(paths) {
        println!("{}", polish_line(&line));
    }
    for line in originals_lines(paths, true) {
        log_line(paths, &polish_line(&line));
    }
    match fetch_latest() {
        Ok(rel) => {
            println!(
                "{}",
                field_row("latest:", 12, &format!("v{}", rel.version_str))
            );
            println!("{}", field_row("asset:", 12, &rel.asset_name));
            let state = check_status(installed.as_ref(), runnable, &rel.version);
            println!("{}", field_row("status:", 12, state));
            if let Some(warn) = stamp_check_result(paths, state) {
                println!("{}", warn);
            }
            log_line(
                paths,
                &format!(
                    "check installed={} latest=v{} status={}",
                    installed
                        .as_ref()
                        .map(|v| format!("v{}", v))
                        .unwrap_or_else(|| "none".to_string()),
                    rel.version_str,
                    state
                ),
            );
            0
        }
        Err(e) => {
            println!("{}", field_row("latest:", 12, "unavailable"));
            println!("{}", rpt_fail(&format!("fetch latest failed: {}", e)));
            log_line(paths, &format!("ERROR check fetch latest failed: {}", e));
            1
        }
    }
}

fn do_doctor(paths: &Paths, extra: &[String]) -> i32 {
    for arg in extra {
        if arg != "--heal" {
            eprintln!("usage: opencode3 doctor [--heal]");
            return 2;
        }
    }
    let rotated = rotate_log_if_needed(paths);
    let _ = ensure_state(paths);
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log_file());
    let mut fails: i32 = 0;
    let mut healed: i32 = 0;
    println!("opencode3 doctor");
    println!();
    println!(
        "{}",
        field_row("install_dir:", 16, &paths.install_dir.display().to_string())
    );
    println!(
        "{}",
        field_row("state_dir:", 16, &paths.state_dir.display().to_string())
    );
    println!(
        "{}",
        field_row("backups_dir:", 16, &paths.backups_dir.display().to_string())
    );
    println!(
        "{}",
        field_row("bin_dir:", 16, &paths.bin_dir.display().to_string())
    );
    println!(
        "{}",
        field_row("log_file:", 16, &paths.log_file().display().to_string())
    );
    println!(
        "{}",
        field_row(
            "baseline_file:",
            16,
            &paths.baseline_file().display().to_string()
        )
    );
    println!(
        "{}",
        field_row(
            "last_check_file:",
            16,
            &paths.last_check_file().display().to_string()
        )
    );
    println!();
    if rotated {
        println!(
            "{}",
            rpt_healed("log rotated: wrapper.log -> wrapper.log.old")
        );
        healed += 1;
    }
    if paths.install_dir.exists() {
        println!("{}", rpt_pass("install dir exists"));
    } else {
        println!(
            "{}",
            rpt_fail(&format!(
                "install dir missing: {}",
                paths.install_dir.display()
            ))
        );
        fails += 1;
    }
    let exe = paths.native_exe();
    if exe.exists() {
        println!(
            "{}",
            rpt_pass(&format!("native exe present: {}", exe.display()))
        );
        match run_version(&exe) {
            Some((v, raw)) => println!(
                "{}",
                rpt_pass(&format!(
                    "native --version exit0: v{} ({})",
                    v,
                    raw.replace('\n', " ")
                ))
            ),
            None => {
                println!("{}", rpt_fail("native --version failed or unparseable"));
                fails += 1;
            }
        }
    } else {
        println!(
            "{}",
            rpt_fail(&format!("native exe missing: {}", exe.display()))
        );
        println!(
            "{}",
            rpt_warn("hint: run `opencode3 update` to install the latest upstream client")
        );
        fails += 1;
    }
    if paths.bundled_exe().exists() {
        println!(
            "{}",
            rpt_pass(&format!(
                "bundled sibling opencode.exe present: {}",
                paths.bundled_exe().display()
            ))
        );
    } else {
        println!(
            "{}",
            rpt_fail(&format!(
                "bundled sibling opencode.exe missing: {}",
                paths.bundled_exe().display()
            ))
        );
        println!("{}", rpt_warn("hint: run `opencode3 update` to restore the bundled sibling with the native client"));
        fails += 1;
    }
    match fs::read_to_string(paths.bundled_version_file()) {
        Ok(t) => println!(
            "{}",
            rpt_pass(&format!("bundled opencode.version present: {}", t.trim()))
        ),
        Err(_) => {
            println!(
                "{}",
                rpt_fail(&format!(
                    "bundled opencode.version missing: {}",
                    paths.bundled_version_file().display()
                ))
            );
            fails += 1;
        }
    }
    for line in bun_lines() {
        println!("{}", polish_line(&line));
    }
    for line in heal_shim_lines(paths) {
        if line.starts_with('\u{21bb}') {
            healed += 1;
        }
        println!("{}", line);
    }
    for line in shim_lines(paths) {
        println!("{}", polish_line(&line));
    }
    for line in heal_originals_baseline_lines(paths) {
        if line.starts_with('\u{21bb}') {
            healed += 1;
        }
        println!("{}", line);
    }
    for line in originals_lines(paths, false) {
        println!("{}", polish_line(&line));
    }
    if paths.state_dir.exists() {
        println!(
            "{}",
            rpt_pass(&format!("state dir exists: {}", paths.state_dir.display()))
        );
    } else {
        println!(
            "{}",
            rpt_warn(&format!("state dir missing: {}", paths.state_dir.display()))
        );
    }
    if paths.log_file().exists() {
        println!(
            "{}",
            rpt_pass(&format!("log file exists: {}", paths.log_file().display()))
        );
    } else {
        println!(
            "{}",
            rpt_warn(&format!("log file missing: {}", paths.log_file().display()))
        );
    }
    if paths.backups_dir.exists() {
        println!("{}", rpt_pass("backups dir exists"));
    } else {
        match fs::create_dir_all(&paths.backups_dir) {
            Ok(()) => {
                println!(
                    "{}",
                    rpt_healed(&format!(
                        "backups dir created: {}",
                        paths.backups_dir.display()
                    ))
                );
                healed += 1;
            }
            Err(e) => println!(
                "{}",
                rpt_warn(&format!(
                    "backups dir absent: {} ({})",
                    paths.backups_dir.display(),
                    e
                ))
            ),
        }
    }
    for line in plugin_doctor_lines(paths) {
        println!("{}", polish_line(&line));
    }
    println!();
    let summary = if fails > 0 {
        if healed > 0 {
            format!(
                "doctor: FAIL ({} failure{}, {} healed)",
                fails,
                if fails == 1 { "" } else { "s" },
                healed
            )
        } else {
            format!(
                "doctor: FAIL ({} failure{})",
                fails,
                if fails == 1 { "" } else { "s" }
            )
        }
    } else if healed > 0 {
        format!("doctor: PASS ({} healed, warnings allowed)", healed)
    } else {
        "doctor: PASS (warnings allowed)".to_string()
    };
    log_line(paths, &summary);
    if fails > 0 {
        1
    } else {
        0
    }
}

fn do_version(paths: &Paths) -> i32 {
    println!(
        "{}",
        field_row(
            "opencode3-wrapper",
            18,
            &format!("v{}", env!("CARGO_PKG_VERSION"))
        )
    );
    let value = match installed_version(paths) {
        Some(v) if native_runnable(paths) => format!("v{}", v),
        Some(_) => "present but --version not runnable".to_string(),
        None if paths.native_exe().exists() => "present but --version not runnable".to_string(),
        None => format!("missing ({})", paths.native_exe().display()),
    };
    println!("{}", field_row("opencode-native", 18, &value));
    0
}

fn do_selftest(paths: &Paths) -> i32 {
    if let Err(e) = ensure_state(paths) {
        eprintln!("ERROR {}", e);
        return 1;
    }
    prune_stale_staging(paths);
    let before = installed_version(paths);
    let rel = match fetch_latest() {
        Ok(r) => r,
        Err(e) => {
            println!("FAIL selftest fetch latest failed: {}", e);
            log_line(paths, &format!("ERROR selftest fetch latest failed: {}", e));
            return 1;
        }
    };
    println!(
        "selftest latest: v{} asset={}",
        rel.version_str, rel.asset_name
    );
    let staging_base = paths.state_dir.join(staging_dir_name());
    if let Err(e) = fs::create_dir_all(&staging_base) {
        println!("FAIL selftest create staging failed: {}", e);
        return 1;
    }
    let result: Result<(String, semver::Version)> = (|| {
        let hash = download_and_verify(&rel, &staging_base)?;
        let unpack_dir = staging_base.join("unpacked");
        unpack_tar_gz(&staging_base.join(&rel.asset_name), &unpack_dir)?;
        let staged_exe = find_native_exe(&unpack_dir)
            .ok_or_else(|| anyhow!("staged opencode-native.exe not found"))?;
        let (v, _) = run_version(&staged_exe).ok_or_else(|| anyhow!("staged --version failed"))?;
        if v != rel.version {
            bail!("staged --version v{} != latest v{}", v, rel.version_str);
        }
        Ok((hash, v))
    })();
    clean_dir(&staging_base);
    match result {
        Ok((hash, v)) => {
            println!("PASS selftest verified sha256={}", hash);
            println!("PASS selftest staged --version: v{}", v);
            println!("PASS selftest staging cleaned: {}", staging_base.display());
            let after = installed_version(paths);
            println!(
                "selftest installed untouched: before={} after={}",
                before
                    .as_ref()
                    .map(|x| format!("v{}", x))
                    .unwrap_or_else(|| "none".to_string()),
                after
                    .as_ref()
                    .map(|x| format!("v{}", x))
                    .unwrap_or_else(|| "none".to_string())
            );
            log_line(
                paths,
                &format!(
                    "selftest PASS latest=v{} sha256={} staged=v{}",
                    rel.version_str, hash, v
                ),
            );
            0
        }
        Err(e) => {
            println!("FAIL selftest: {}", e);
            log_line(paths, &format!("ERROR selftest failed: {}", e));
            1
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BunDecision {
    Respect(String),
    Inject(PathBuf),
    NoBun,
}

fn decide_bun(env_val: Option<String>, candidates: &[(PathBuf, bool)]) -> BunDecision {
    if let Some(v) = env_val {
        if !v.is_empty() {
            return BunDecision::Respect(v);
        }
    }
    for (path, exists) in candidates {
        if *exists {
            return BunDecision::Inject(path.clone());
        }
    }
    BunDecision::NoBun
}

fn highest_versioned_name(names: &[String]) -> Option<String> {
    let mut best: Option<(semver::Version, String)> = None;
    for name in names {
        if name == "current" {
            continue;
        }
        let Some(v) = parse_version_str(name) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((cur, _)) => v > *cur,
        };
        if replace {
            best = Some((v, name.clone()));
        }
    }
    best.map(|(_, n)| n)
}

fn bun_candidates() -> Vec<(PathBuf, bool)> {
    #[cfg(windows)]
    {
        let base = env::var_os("SCOOP")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("scoop"))
            .join("apps")
            .join("bun");
        let current = base.join("current").join("bun.exe");
        let mut list: Vec<(PathBuf, bool)> = vec![(current.clone(), current.exists())];
        let names: Vec<String> = fs::read_dir(&base)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        if let Some(name) = highest_versioned_name(&names) {
            let cand = base.join(name).join("bun.exe");
            list.push((cand.clone(), cand.exists()));
        }
        let shims = base
            .parent()
            .and_then(|apps| apps.parent())
            .map(|scoop| scoop.join("shims").join("bun.exe"))
            .unwrap_or_else(|| PathBuf::from("bun.exe"));
        list.push((shims.clone(), shims.exists()));
        return list;
    }
    #[cfg(not(windows))]
    {
        let mut list: Vec<(PathBuf, bool)> = Vec::new();
        let home = home_dir();
        for cand in [
            home.join(".bun").join("bin").join("bun"),
            PathBuf::from("/opt/homebrew/bin/bun"),
            PathBuf::from("/usr/local/bin/bun"),
        ] {
            list.push((cand.clone(), cand.exists()));
        }
        if let Some(paths) = env::var_os("PATH") {
            for dir in env::split_paths(&paths) {
                let cand = dir.join("bun");
                if cand.exists() {
                    list.push((cand.clone(), true));
                    break;
                }
            }
        }
        return list;
    }
    #[allow(unreachable_code)]
    Vec::new()
}

fn bun_lines() -> Vec<String> {
    bun_lines_with(env::var("OPENCODE_BUN").ok(), &bun_candidates())
}

fn bun_lines_with(env_val: Option<String>, candidates: &[(PathBuf, bool)]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    match &env_val {
        Some(v) if !v.is_empty() => lines.push(format!("OPENCODE_BUN: {}", v)),
        _ => lines.push("OPENCODE_BUN: unset".to_string()),
    }
    match decide_bun(env_val, candidates) {
        BunDecision::Respect(v) => {
            lines.push("bun effective source: env".to_string());
            if !Path::new(&v).is_absolute() {
                lines.push(format!("WARN OPENCODE_BUN set but relative: {}", v));
            } else if !Path::new(&v).exists() {
                lines.push(format!("WARN OPENCODE_BUN missing: {}", v));
            }
        }
        BunDecision::Inject(cand) => lines.push(format!(
            "bun effective source: inject-candidate {} (env-unset)",
            cand.display()
        )),
        BunDecision::NoBun => {
            lines.push("bun effective source: none".to_string());
            lines.push("WARN OPENCODE_BUN unset and no bun candidate found".to_string());
        }
    }
    lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompatDecision {
    HasTui,
    WouldStub,
    WouldStubCheck,
    SkipNotPlugin,
    Script,
    NativeSkipped,
}

/// Upstream carrier mirror (cli-rs docs/plugins.md "Where plugins are found"):
/// plugin.toml contract 2.x -> script carrier; native libraries never load;
/// any other plugin-like directory -> JS host (loads its TUI module if present).
fn carrier_decision(
    native_lib: Option<&str>,
    script_contract: Option<&str>,
    plugin_like: bool,
    has_tui_file: bool,
    pkg_has_tui_export: bool,
    check_only: bool,
) -> CompatDecision {
    if let Some(_lib) = native_lib {
        return CompatDecision::NativeSkipped;
    }
    if let Some(contract) = script_contract {
        if contract.starts_with("2.") || contract == "2" {
            return CompatDecision::Script;
        }
        // contract 1.x is the desktop app's gui-experimental manifest: JS host path below.
    }
    if !plugin_like {
        CompatDecision::SkipNotPlugin
    } else if has_tui_file || pkg_has_tui_export {
        CompatDecision::HasTui
    } else if check_only {
        CompatDecision::WouldStubCheck
    } else {
        CompatDecision::WouldStub
    }
}

fn plugin_toml_contract(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("contract") {
            let rest = rest.trim_start().strip_prefix('=')?.trim();
            let value = rest.trim_matches(|c| c == '"' || c == '\'');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Verified on preview.6 (isolated-config experiment): upstream loader skips
/// missing-TUI server-only directories cleanly, so stubs are only for older
/// natives (or forced with --stub).
fn stub_allowed_for(version: Option<&semver::Version>, force: bool) -> bool {
    if force {
        return true;
    }
    match version {
        Some(v) => match parse_version_str("0.1.0-preview.6") {
            Some(gate) => v < &gate,
            None => true,
        },
        None => true,
    }
}

fn log_line_is_plugin_failure(line: &str) -> bool {
    line.contains("failed to load plugin")
}

fn upstream_log_dir() -> PathBuf {
    if let Some(x) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(x).join("opencode").join("log");
    }
    home_dir()
        .join(".local")
        .join("share")
        .join("opencode")
        .join("log")
}

fn plugin_log_failures() -> Vec<String> {
    let dir = upstream_log_dir();
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    if let Ok(rd) = fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().map(|e| e == "log").unwrap_or(false) {
                if let Ok(meta) = entry.metadata() {
                    if let Ok(mtime) = meta.modified() {
                        if newest.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                            newest = Some((mtime, path));
                        }
                    }
                }
            }
        }
    }
    let Some((_, path)) = newest else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(300);
    lines[start..]
        .iter()
        .filter(|l| log_line_is_plugin_failure(l))
        .map(|l| l.trim().to_string())
        .collect()
}

#[allow(dead_code)]
fn compat_decision(
    _name: &str,
    plugin_like: bool,
    has_tui_file: bool,
    pkg_has_tui_export: bool,
    check_only: bool,
) -> CompatDecision {
    carrier_decision(
        None,
        None,
        plugin_like,
        has_tui_file,
        pkg_has_tui_export,
        check_only,
    )
}

fn stub_content(name: &str) -> String {
    let id = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "import {{ Plugin }} from \"@opencode/plugin/tui\"\n\nexport default Plugin.define({{\n  id: {},\n  setup: async () => {{}},\n}})\n",
        id
    )
}

fn pkg_has_tui_export(text: &str) -> Result<bool, serde_json::Error> {
    let value: Value = serde_json::from_str(text)?;
    Ok(value
        .get("exports")
        .and_then(|e| e.as_object())
        .map(|o| o.contains_key("./tui"))
        .unwrap_or(false))
}

#[derive(Debug, Clone, PartialEq)]
enum JsoncToken {
    Str(String),
    Punct(char),
}

fn tokenize_jsonc(text: &str) -> Vec<JsoncToken> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens: Vec<JsoncToken> = Vec::new();
    let mut i: usize = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        if c == '"' {
            i += 1;
            let mut s = String::new();
            while i < chars.len() {
                let ch = chars[i];
                if ch == '"' {
                    i += 1;
                    break;
                }
                if ch == '\\' {
                    i += 1;
                    if i >= chars.len() {
                        break;
                    }
                    let e = chars[i];
                    match e {
                        'u' => {
                            if i + 4 < chars.len() {
                                let hex: String = chars[i + 1..i + 5].iter().collect();
                                if let Ok(n) = u32::from_str_radix(&hex, 16) {
                                    if let Some(decoded) = char::from_u32(n) {
                                        s.push(decoded);
                                    }
                                }
                                i += 4;
                            } else {
                                s.push('u');
                            }
                        }
                        'n' => s.push('\n'),
                        't' => s.push('\t'),
                        'r' => s.push('\r'),
                        'b' => s.push('\u{0008}'),
                        'f' => s.push('\u{000C}'),
                        other => s.push(other),
                    }
                    i += 1;
                    continue;
                }
                s.push(ch);
                i += 1;
            }
            tokens.push(JsoncToken::Str(s));
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        tokens.push(JsoncToken::Punct(c));
        i += 1;
    }
    tokens
}

fn extract_plugins_specs(text: &str) -> Vec<String> {
    let tokens = tokenize_jsonc(text);
    let mut result: Vec<String> = Vec::new();
    let mut idx: usize = 0;
    while idx < tokens.len() {
        if tokens[idx] == JsoncToken::Str("plugins".to_string())
            && idx + 2 < tokens.len()
            && tokens[idx + 1] == JsoncToken::Punct(':')
            && tokens[idx + 2] == JsoncToken::Punct('[')
        {
            let mut depth: i32 = 1;
            let mut j: usize = idx + 3;
            while j < tokens.len() && depth > 0 {
                match &tokens[j] {
                    JsoncToken::Punct('[') => depth += 1,
                    JsoncToken::Punct(']') => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    JsoncToken::Str(s) => {
                        if depth == 1 {
                            result.push(s.clone());
                        }
                    }
                    JsoncToken::Punct(_) => {}
                }
                j += 1;
            }
            idx = j;
        }
        idx += 1;
    }
    result
}

fn parse_plugin_spec(spec: &str) -> (String, Option<String>) {
    if let Some(rest) = spec.strip_prefix('@') {
        if let Some(pos) = rest.rfind('@') {
            if pos + 1 < rest.len() {
                return (
                    format!("@{}", &rest[..pos]),
                    Some(rest[pos + 1..].to_string()),
                );
            }
        }
        return (spec.to_string(), None);
    }
    if let Some(pos) = spec.rfind('@') {
        if pos > 0 && pos + 1 < spec.len() {
            return (spec[..pos].to_string(), Some(spec[pos + 1..].to_string()));
        }
    }
    (spec.to_string(), None)
}

struct PluginDirScan {
    name: String,
    path: PathBuf,
    decision: CompatDecision,
    skip_reason: Option<String>,
    warn_bad_pkg: bool,
    warn_detail: String,
    tui_source: String,
    carrier_detail: String,
}

fn scan_one_plugin_dir(path: &Path, name: String, check_only: bool) -> PluginDirScan {
    let native_lib = ["plugin.so", "plugin.dylib", "plugin.dll"]
        .iter()
        .find(|f| path.join(**f).is_file())
        .map(|f| f.to_string());
    let script_contract = fs::read_to_string(path.join("plugin.toml"))
        .ok()
        .and_then(|text| plugin_toml_contract(&text));
    let plugin_like = [
        "index.js",
        "index.ts",
        "index.tsx",
        "index.mjs",
        "package.json",
        "plugin.toml",
        "init.js",
    ]
    .iter()
    .any(|f| path.join(f).is_file());
    let mut tui_file: Option<String> = None;
    for f in ["tui.js", "tui.ts", "tui.tsx", "tui.mjs"] {
        if path.join(f).is_file() {
            tui_file = Some(f.to_string());
            break;
        }
    }
    if tui_file.is_none() {
        for f in ["index.js", "index.ts", "index.tsx", "index.mjs"] {
            if path.join("tui").join(f).is_file() {
                tui_file = Some(format!("tui/{}", f));
                break;
            }
        }
    }
    let pkg_path = path.join("package.json");
    let mut pkg_export = false;
    let mut warn_bad_pkg = false;
    let mut warn_detail = String::new();
    if pkg_path.is_file() {
        match fs::read_to_string(&pkg_path) {
            Ok(text) => match pkg_has_tui_export(&text) {
                Ok(b) => pkg_export = b,
                Err(e) => {
                    warn_bad_pkg = true;
                    warn_detail = format!("bad-package-json parse error: {}", e);
                }
            },
            Err(e) => {
                warn_bad_pkg = true;
                warn_detail = format!("bad-package-json unreadable: {}", e);
            }
        }
    }
    let decision = carrier_decision(
        native_lib.as_deref(),
        script_contract.as_deref(),
        plugin_like,
        tui_file.is_some(),
        pkg_export,
        check_only,
    );
    let tui_source = if let Some(tf) = tui_file {
        tf
    } else if pkg_export {
        "package.json './tui' export".to_string()
    } else {
        String::new()
    };
    let carrier_detail = match &decision {
        CompatDecision::Script => format!(
            "plugin.toml contract={}",
            script_contract.as_deref().unwrap_or("?")
        ),
        CompatDecision::NativeSkipped => format!(
            "{} (native libraries do not load upstream)",
            native_lib.as_deref().unwrap_or("?native")
        ),
        _ => String::new(),
    };
    PluginDirScan {
        name,
        path: path.to_path_buf(),
        decision,
        skip_reason: None,
        warn_bad_pkg,
        warn_detail,
        tui_source,
        carrier_detail,
    }
}

fn plugin_dir_within_root(plugins_dir: &Path, plugin_dir: &Path) -> bool {
    match (fs::canonicalize(plugins_dir), fs::canonicalize(plugin_dir)) {
        (Ok(root), Ok(dir)) => dir.parent() == Some(root.as_path()),
        _ => false,
    }
}

fn scan_plugins(
    plugins_dir: &Path,
    check_only: bool,
) -> Result<Vec<PluginDirScan>, std::io::Error> {
    let mut entries: Vec<_> = fs::read_dir(plugins_dir)?.flatten().collect();
    entries.sort_by_key(|e| e.file_name().to_string_lossy().to_string());
    let mut scans: Vec<PluginDirScan> = Vec::new();
    for entry in entries {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if file_type.is_symlink() {
            if !path.is_dir() {
                continue;
            }
            scans.push(PluginDirScan {
                name,
                path,
                decision: CompatDecision::SkipNotPlugin,
                skip_reason: Some("symlinked plugin dir (not followed)".to_string()),
                warn_bad_pkg: false,
                warn_detail: String::new(),
                tui_source: String::new(),
                carrier_detail: String::new(),
            });
            continue;
        }
        if !file_type.is_dir() {
            continue;
        }
        if name.starts_with('.') || name == "node_modules" {
            let reason = if name == "node_modules" {
                "node_modules".to_string()
            } else {
                "hidden".to_string()
            };
            scans.push(PluginDirScan {
                name,
                path,
                decision: CompatDecision::SkipNotPlugin,
                skip_reason: Some(reason),
                warn_bad_pkg: false,
                warn_detail: String::new(),
                tui_source: String::new(),
                carrier_detail: String::new(),
            });
            continue;
        }
        scans.push(scan_one_plugin_dir(&path, name, check_only));
    }
    Ok(scans)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfiguredClass {
    HasTui,
    ServerOnly,
    NotFound,
}

fn cache_bases(root: &Path) -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = vec![root.join(".cache").join("opencode").join("npm")];
    let home = home_dir();
    let home_base = home.join(".cache").join("opencode").join("npm");
    if !bases[0].exists() && home_base.exists() {
        bases.push(home_base);
    }
    bases
}

fn max_numeric_generation(dir: &Path) -> Option<String> {
    let entries: Vec<_> = fs::read_dir(dir).ok()?.flatten().collect();
    let mut best: Option<(u64, String)> = None;
    for entry in entries {
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(n) = name.parse::<u64>() else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((cur, _)) => n > *cur,
        };
        if replace {
            best = Some((n, name));
        }
    }
    best.map(|(_, n)| n)
}

fn locate_cache_manifest_in_base(
    base: &Path,
    name: &str,
    version: Option<&str>,
) -> (Option<PathBuf>, PathBuf) {
    let base = base.to_path_buf();
    let cache_dir: Option<PathBuf> = match version {
        Some(v) => {
            let d = base.join(format!("{}@{}", name, v));
            if d.is_dir() {
                Some(d)
            } else {
                None
            }
        }
        None => {
            let latest = base.join(format!("{}@latest", name));
            if latest.is_dir() {
                Some(latest)
            } else {
                let (parent, prefix) = match name.strip_prefix('@') {
                    Some(rest) => match rest.split_once('/') {
                        Some((scope, plain)) => {
                            (base.join(format!("@{}", scope)), format!("{}@", plain))
                        }
                        None => (base.clone(), format!("{}@", name)),
                    },
                    None => (base.clone(), format!("{}@", name)),
                };
                let mut cands: Vec<PathBuf> = fs::read_dir(&parent)
                    .map(|rd| {
                        rd.flatten()
                            .map(|e| e.path())
                            .filter(|p| {
                                p.is_dir()
                                    && p.file_name()
                                        .map(|n| n.to_string_lossy().starts_with(&prefix))
                                        .unwrap_or(false)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                cands.sort();
                cands.pop()
            }
        }
    };
    match cache_dir {
        Some(dir) => match max_numeric_generation(&dir) {
            Some(gen) => {
                let manifest = dir
                    .join(gen)
                    .join("node_modules")
                    .join(name)
                    .join("package.json");
                (Some(manifest.clone()), manifest)
            }
            None => {
                let expected = dir
                    .join("<generation>")
                    .join("node_modules")
                    .join(name)
                    .join("package.json");
                (None, expected)
            }
        },
        None => {
            let expected = match version {
                Some(v) => base.join(format!("{}@{}", name, v)),
                None => base.join(format!("{}@latest", name)),
            };
            (None, expected)
        }
    }
}

fn locate_cache_manifest(
    root: &Path,
    name: &str,
    version: Option<&str>,
) -> (Option<PathBuf>, PathBuf) {
    let mut first_detail: Option<PathBuf> = None;
    for base in cache_bases(root) {
        let (manifest, detail) = locate_cache_manifest_in_base(&base, name, version);
        if first_detail.is_none() {
            first_detail = Some(detail.clone());
        }
        if manifest.is_some() {
            return (manifest, detail);
        }
    }
    let fallback = cache_bases(root)
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from(".cache"));
    (None, first_detail.unwrap_or(fallback))
}

fn classify_configured(root: &Path, spec: &str) -> (ConfiguredClass, PathBuf) {
    let (name, version) = parse_plugin_spec(spec);
    let (manifest_opt, detail) = locate_cache_manifest(root, &name, version.as_deref());
    let Some(manifest) = manifest_opt else {
        return (ConfiguredClass::NotFound, detail);
    };
    match fs::read_to_string(&manifest) {
        Ok(text) => match pkg_has_tui_export(&text) {
            Ok(true) => (ConfiguredClass::HasTui, manifest),
            Ok(false) => (ConfiguredClass::ServerOnly, manifest),
            Err(_) => (ConfiguredClass::NotFound, manifest),
        },
        Err(_) => (ConfiguredClass::NotFound, manifest),
    }
}

fn configured_report(root: &Path) -> (Vec<String>, (usize, usize, usize)) {
    let mut lines: Vec<String> = Vec::new();
    let mut counts: (usize, usize, usize) = (0, 0, 0);
    let cfg_path = root.join("opencode.jsonc");
    let specs = fs::read_to_string(&cfg_path)
        .map(|t| extract_plugins_specs(&t))
        .unwrap_or_default();
    for spec in &specs {
        let (class, path) = classify_configured(root, spec);
        let cat = match class {
            ConfiguredClass::HasTui => {
                counts.0 += 1;
                "CONFIGURED-HAS-TUI"
            }
            ConfiguredClass::ServerOnly => {
                counts.1 += 1;
                "CONFIGURED-SERVER-ONLY"
            }
            ConfiguredClass::NotFound => {
                counts.2 += 1;
                "CONFIGURED-NOT-FOUND"
            }
        };
        if class == ConfiguredClass::NotFound {
            lines.push(format!(
                "configured {}: {} (WARN) {}",
                spec,
                cat,
                path.display()
            ));
        } else {
            lines.push(format!("configured {}: {} {}", spec, cat, path.display()));
        }
    }
    let client_path = root.join("cli.json");
    let client_specs = fs::read_to_string(&client_path)
        .map(|t| extract_plugins_specs(&t))
        .unwrap_or_default();
    if client_specs.is_empty() {
        lines.push("client-configured: none".to_string());
    } else {
        for spec in &client_specs {
            let (class, path) = classify_configured(root, spec);
            let cat = match class {
                ConfiguredClass::HasTui => "CLIENT-CONFIGURED-HAS-TUI",
                ConfiguredClass::ServerOnly => "CLIENT-CONFIGURED-SERVER-ONLY",
                ConfiguredClass::NotFound => "CLIENT-CONFIGURED-NOT-FOUND",
            };
            if class == ConfiguredClass::NotFound {
                lines.push(format!(
                    "client-configured {}: {} (WARN) {}",
                    spec,
                    cat,
                    path.display()
                ));
            } else {
                lines.push(format!(
                    "client-configured {}: {} {}",
                    spec,
                    cat,
                    path.display()
                ));
            }
        }
    }
    (lines, counts)
}

fn plugin_doctor_lines(paths: &Paths) -> Vec<String> {
    let mut lines: Vec<String> = vec![format!("plugins_dir: {}", paths.plugins_dir.display())];
    match scan_plugins(&paths.plugins_dir, true) {
        Ok(scans) => {
            let mut has_tui: usize = 0;
            let mut script: usize = 0;
            let mut native_skipped: usize = 0;
            let mut missing_tui: usize = 0;
            let mut skip: usize = 0;
            let mut warn: usize = 0;
            for scan in &scans {
                match scan.decision {
                    CompatDecision::HasTui => has_tui += 1,
                    CompatDecision::WouldStub | CompatDecision::WouldStubCheck => missing_tui += 1,
                    CompatDecision::SkipNotPlugin => skip += 1,
                    CompatDecision::Script => script += 1,
                    CompatDecision::NativeSkipped => native_skipped += 1,
                }
                if scan.warn_bad_pkg {
                    warn += 1;
                }
            }
            lines.push(format!(
                "plugins scan: has-tui={} script={} native-skipped={} missing-tui={} skip-not-plugin={} warn={}",
                has_tui, script, native_skipped, missing_tui, skip, warn
            ));
            let (cfg_lines, counts) = configured_report(&paths.root);
            lines.extend(cfg_lines);
            lines.push(format!(
                "plugins configured: has-tui={} server-only={} not-found={}",
                counts.0, counts.1, counts.2
            ));
            if !stub_allowed_for(installed_version(paths).as_ref(), false) {
                // Upstream loader handles server-only dirs; no remedy needed.
            } else {
                for scan in &scans {
                    if matches!(
                        scan.decision,
                        CompatDecision::WouldStub | CompatDecision::WouldStubCheck
                    ) {
                        lines.push(format!(
                            "WARN plugin '{}' missing tui; remedy: run: opencode3 compat --stub",
                            scan.name
                        ));
                    }
                }
            }
            let log_failures = plugin_log_failures();
            if !log_failures.is_empty() {
                lines.push(format!(
                    "WARN upstream plugin load failures in log: {} (latest: {})",
                    log_failures.len(),
                    log_failures.last().map(|s| s.as_str()).unwrap_or("")
                ));
            }
        }
        Err(e) => lines.push(format!(
            "WARN plugins dir unreadable: {}: {}",
            paths.plugins_dir.display(),
            e
        )),
    }
    lines
}

fn stub_tmp_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn write_stub_new(stub_path: &Path, name: &str) -> std::io::Result<bool> {
    write_stub_new_with(stub_path, name, |f, bytes| f.write_all(bytes))
}

/// Write the stub to a temp sibling, then rename it into place. An existing
/// tui.js is never overwritten, and a failed write leaves no partial file.
fn write_stub_new_with<W>(stub_path: &Path, name: &str, mut write: W) -> std::io::Result<bool>
where
    W: FnMut(&mut File, &[u8]) -> std::io::Result<()>,
{
    match fs::symlink_metadata(stub_path) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let parent = stub_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = stub_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "tui.js".to_string());
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{}",
        file_name,
        std::process::id(),
        stub_tmp_seq()
    ));
    let content = stub_content(name);
    let written = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        write(&mut f, content.as_bytes())?;
        f.sync_all().ok();
        Ok(())
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    match fs::symlink_metadata(stub_path) {
        Ok(_) => {
            let _ = fs::remove_file(&tmp);
            return Ok(false);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    match fs::rename(&tmp, stub_path) {
        Ok(()) => Ok(true),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn do_compat(paths: &Paths, extra: &[String]) -> i32 {
    let mut check_only = false;
    let mut force_stub = false;
    for arg in extra {
        match arg.as_str() {
            "--check" => check_only = true,
            "--stub" => force_stub = true,
            _ => {
                eprintln!("usage: opencode3 compat [--check] [--stub]");
                eprintln!(
                    "inventory + upstream validation; stubs only for older natives or with --stub"
                );
                return 2;
            }
        }
    }
    let stub_allowed = stub_allowed_for(installed_version(paths).as_ref(), force_stub);
    let scans = match scan_plugins(&paths.plugins_dir, check_only) {
        Ok(s) => s,
        Err(e) => {
            println!(
                "ERROR plugins dir unreadable: {}: {}",
                paths.plugins_dir.display(),
                e
            );
            return 1;
        }
    };
    let mut had_write_error = false;
    for scan in &scans {
        if let Some(reason) = &scan.skip_reason {
            println!("compat {}: SKIP-NOT-PLUGIN {}", scan.name, reason);
            continue;
        }
        let warn_prefix = if scan.warn_bad_pkg {
            format!("WARN {}; ", scan.warn_detail)
        } else {
            String::new()
        };
        match scan.decision {
            CompatDecision::HasTui => {
                println!(
                    "compat {}: {}HAS-TUI {}",
                    scan.name, warn_prefix, scan.tui_source
                );
            }
            CompatDecision::SkipNotPlugin => {
                println!("compat {}: {}SKIP-NOT-PLUGIN", scan.name, warn_prefix);
            }
            CompatDecision::WouldStubCheck => {
                if stub_allowed {
                    println!(
                        "compat {}: {}SERVER-ONLY tui.js missing (would stub; run without --check to apply)",
                        scan.name, warn_prefix
                    );
                } else {
                    println!(
                        "compat {}: {}SERVER-ONLY tui.js missing (upstream handles; --stub forces legacy stub)",
                        scan.name, warn_prefix
                    );
                }
            }
            CompatDecision::Script => {
                let exe = paths.native_exe();
                if exe.exists() {
                    match Command::new(&exe)
                        .arg("plugin")
                        .arg("check")
                        .arg(&scan.path)
                        .output()
                    {
                        Ok(out) if out.status.success() => {
                            println!(
                                "compat {}: {}SCRIPT-OK {}",
                                scan.name, warn_prefix, scan.carrier_detail
                            );
                        }
                        Ok(out) => {
                            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            let first = detail.lines().next().unwrap_or("check failed");
                            println!(
                                "compat {}: {}SCRIPT-INVALID {}: {}",
                                scan.name, warn_prefix, scan.carrier_detail, first
                            );
                        }
                        Err(e) => {
                            println!(
                                "compat {}: {}SCRIPT {} (plugin check spawn failed: {})",
                                scan.name, warn_prefix, scan.carrier_detail, e
                            );
                        }
                    }
                } else {
                    println!(
                        "compat {}: {}SCRIPT {} (native missing; unverified)",
                        scan.name, warn_prefix, scan.carrier_detail
                    );
                }
            }
            CompatDecision::NativeSkipped => {
                println!(
                    "compat {}: {}NATIVE-SKIPPED {}",
                    scan.name, warn_prefix, scan.carrier_detail
                );
            }
            CompatDecision::WouldStub if !stub_allowed => {
                println!(
                    "compat {}: {}SERVER-ONLY tui.js missing (upstream handles; --stub forces legacy stub)",
                    scan.name, warn_prefix
                );
            }
            CompatDecision::WouldStub => {
                let stub_path = scan.path.join("tui.js");
                if !plugin_dir_within_root(&paths.plugins_dir, &scan.path) {
                    had_write_error = true;
                    println!(
                        "compat {}: {}ERROR stub-write-refused: plugin dir resolves outside plugins dir: {}",
                        scan.name,
                        warn_prefix,
                        scan.path.display()
                    );
                    continue;
                }
                match write_stub_new(&stub_path, &scan.name) {
                    Ok(true) => {
                        println!(
                            "compat {}: {}STUBBED {}",
                            scan.name,
                            warn_prefix,
                            stub_path.display()
                        );
                    }
                    Ok(false) => {
                        println!(
                            "compat {}: {}HAS-TUI tui.js present",
                            scan.name, warn_prefix
                        );
                    }
                    Err(e) => {
                        had_write_error = true;
                        println!(
                            "compat {}: {}ERROR stub-write-failed {}: {}",
                            scan.name,
                            warn_prefix,
                            stub_path.display(),
                            e
                        );
                    }
                }
            }
        }
    }
    for line in configured_report(&paths.root).0 {
        println!("{}", line);
    }
    if had_write_error {
        1
    } else {
        0
    }
}
fn exit_code_from_status(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

fn do_launch(paths: &Paths, args: &[String]) -> i32 {
    let _ = ensure_state(paths);
    let exe = paths.native_exe();
    if !exe.exists() {
        log_line(
            paths,
            "native exe missing; running maintain inline before launch",
        );
        let _ = do_maintain(paths);
        if !exe.exists() {
            eprintln!(
                "ERROR native exe still missing after maintain: {}",
                exe.display()
            );
            return 1;
        }
    } else if is_stale(read_last_check(paths), now_unix()) {
        if let Ok(self_exe) = env::current_exe() {
            let mut spawn_cmd = Command::new(self_exe);
            spawn_cmd
                .arg("maintain")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            spawn_cmd.creation_flags(CREATE_NO_WINDOW);
            let spawned = spawn_cmd.spawn();
            if let Ok(mut child) = spawned {
                let _ = child.try_wait();
            }
        }
    }
    let decision = decide_bun(env::var("OPENCODE_BUN").ok(), &bun_candidates());
    let mut cmd = Command::new(&exe);
    cmd.args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    match &decision {
        BunDecision::Respect(_) => {}
        BunDecision::Inject(cand) => {
            log_file_only(
                paths,
                &format!("OPENCODE_BUN injection: {} (env-unset)", cand.display()),
            );
            cmd.env("OPENCODE_BUN", cand);
        }
        BunDecision::NoBun => {
            log_file_only(
                paths,
                "OPENCODE_BUN: no bun candidate found; spawning without injection (env-unset)",
            );
        }
    }
    let status = cmd.status();
    match status {
        Ok(s) => exit_code_from_status(&s),
        Err(e) => {
            eprintln!("ERROR launch failed: {}", e);
            1
        }
    }
}

fn do_install_shim(paths: &Paths) -> i32 {
    let src = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("ERROR current exe: {}", e);
            return 1;
        }
    };
    let dst = paths.shim_exe();
    if same_file(&src, &dst) {
        println!("shim already current exe: {}", dst.display());
        return 0;
    }
    if let Err(e) = fs::create_dir_all(&paths.bin_dir) {
        eprintln!("ERROR create bin dir {}: {}", paths.bin_dir.display(), e);
        return 1;
    }
    match copy_file_atomic(&src, &dst) {
        Ok(()) => {
            println!("installed shim: {} -> {}", src.display(), dst.display());
            println!("ensure {} is on your PATH", paths.bin_dir.display());
            0
        }
        Err(e) => {
            eprintln!("ERROR copy shim to {}: {}", dst.display(), e);
            1
        }
    }
}

fn usage_error(usage: &str) -> i32 {
    eprintln!("usage: {}", usage);
    2
}

fn dispatch(paths: &Paths, args: &[String]) -> i32 {
    let extra: &[String] = if args.len() > 1 { &args[1..] } else { &[] };
    match args.first().map(|s| s.as_str()) {
        Some("maintain") => {
            if !extra.is_empty() {
                return usage_error("opencode3 maintain");
            }
            do_maintain(paths)
        }
        Some("update") => do_update(paths, extra),
        Some("check") => {
            if !extra.is_empty() {
                return usage_error("opencode3 check");
            }
            do_check(paths)
        }
        Some("doctor") => do_doctor(paths, extra),
        Some("version") => {
            if !extra.is_empty() {
                return usage_error("opencode3 version");
            }
            do_version(paths)
        }
        Some("selftest") => {
            if !extra.is_empty() {
                return usage_error("opencode3 selftest");
            }
            do_selftest(paths)
        }
        Some("compat") => do_compat(paths, extra),
        Some("install-shim") => {
            if !extra.is_empty() {
                return usage_error("opencode3 install-shim");
            }
            do_install_shim(paths)
        }
        _ => do_launch(paths, args),
    }
}

fn main() -> ExitCode {
    let paths = Paths::from_env();
    let args: Vec<String> = env::args().skip(1).collect();
    let code: i32 = dispatch(&paths, &args);
    ExitCode::from(code.clamp(0, 255) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_output() {
        let v = parse_version_from_output("opencode-native v0.1.0-preview.3\n").unwrap();
        assert_eq!(v.to_string(), "0.1.0-preview.3");
        let v2 = parse_version_from_output("something v1.2.3 other").unwrap();
        assert_eq!(v2.to_string(), "1.2.3");
        assert!(parse_version_from_output("no version here").is_none());
        assert!(parse_version_from_output("opencode-native v").is_none());
    }

    #[test]
    fn parse_version_str_variants() {
        assert_eq!(
            parse_version_str(" 0.1.0-preview.5 \n")
                .unwrap()
                .to_string(),
            "0.1.0-preview.5"
        );
        assert_eq!(parse_version_str("v2.4.6").unwrap().to_string(), "2.4.6");
        assert!(parse_version_str("not-a-version").is_none());
    }

    #[test]
    fn select_latest_preview_and_release() {
        let tags = vec![
            "cli-rs-v0.1.0-preview.3".to_string(),
            "cli-rs-v0.1.0-preview.5".to_string(),
            "v9.9.9".to_string(),
            "cli-rs-v0.0.9".to_string(),
        ];
        let (ver_str, ver) = select_latest(&tags).unwrap();
        assert_eq!(ver_str, "0.1.0-preview.5");
        assert_eq!(ver.to_string(), "0.1.0-preview.5");
        let tags2 = vec![
            "cli-rs-v0.1.0-preview.5".to_string(),
            "cli-rs-v0.1.0".to_string(),
        ];
        let (ver_str2, _) = select_latest(&tags2).unwrap();
        assert_eq!(ver_str2, "0.1.0");
        assert!(select_latest(&vec!["other-v1.0.0".to_string()]).is_none());
    }

    #[test]
    fn asset_name_construction() {
        #[cfg(windows)]
        assert_eq!(
            asset_filename("0.1.0-preview.5"),
            "opencode-native-0.1.0-preview.5-x86_64-pc-windows-msvc.tar.gz"
        );
        #[cfg(not(windows))]
        assert!(asset_filename("0.1.0-preview.5").ends_with(".tar.gz"));
        assert!(asset_filename("0.1.0").contains("0.1.0"));
        assert!(platform_triple().is_some());
    }

    #[test]
    fn triple_for_upstream_assets() {
        assert_eq!(
            triple_for("windows", "x86_64", "gnu"),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(
            triple_for("windows", "aarch64", "gnu"),
            Some("aarch64-pc-windows-msvc")
        );
        assert_eq!(
            triple_for("linux", "x86_64", "gnu"),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            triple_for("linux", "x86_64", "musl"),
            Some("x86_64-unknown-linux-musl")
        );
        assert_eq!(
            triple_for("linux", "aarch64", "gnu"),
            Some("aarch64-unknown-linux-gnu")
        );
        assert_eq!(
            triple_for("linux", "aarch64", "musl"),
            Some("aarch64-unknown-linux-musl")
        );
        assert_eq!(
            triple_for("macos", "x86_64", "gnu"),
            Some("x86_64-apple-darwin")
        );
        assert_eq!(
            triple_for("macos", "aarch64", "gnu"),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(triple_for("freebsd", "x86_64", "gnu"), None);
        assert_eq!(triple_for("windows", "arm64", "gnu"), None);
    }

    #[test]
    fn github_token_selection() {
        assert_eq!(
            github_token_from(Some(" a ".into()), Some("b".into())).as_deref(),
            Some("a")
        );
        assert_eq!(
            github_token_from(Some("  ".into()), Some("b".into())).as_deref(),
            Some("b")
        );
        assert_eq!(
            github_token_from(None, Some(" tok ".into())).as_deref(),
            Some("tok")
        );
        assert_eq!(github_token_from(Some(String::new()), None), None);
        assert_eq!(github_token_from(None, None), None);
    }

    #[test]
    fn github_auth_only_for_api_host() {
        assert!(wants_github_auth(
            "https://api.github.com/repos/anomalyco/opencode/releases?per_page=100&page=1"
        ));
        assert!(!wants_github_auth(
            "https://github.com/anomalyco/opencode/releases/download/cli-rs-v0.1.0-preview.9/opencode-native-0.1.0-preview.9-x86_64-pc-windows-msvc.tar.gz"
        ));
        assert!(!wants_github_auth(
            "https://objects.githubusercontent.com/asset"
        ));
    }

    #[test]
    fn carrier_classification_rules() {
        use CompatDecision::*;
        assert_eq!(
            carrier_decision(Some("plugin.dll"), None, true, false, false, false),
            NativeSkipped
        );
        assert_eq!(
            carrier_decision(None, Some("2.0"), true, false, false, false),
            Script
        );
        assert_eq!(
            carrier_decision(None, Some("2.1"), false, false, false, false),
            Script
        );
        assert_eq!(
            carrier_decision(None, Some("1.0"), true, true, false, false),
            HasTui
        );
        assert_eq!(
            carrier_decision(None, Some("1.0"), true, false, false, true),
            WouldStubCheck
        );
        assert_eq!(
            carrier_decision(None, None, false, false, false, false),
            SkipNotPlugin
        );
    }

    #[test]
    fn toml_contract_and_gate_rules() {
        assert_eq!(
            plugin_toml_contract("id = \"x\"\ncontract = \"2.0\"\n").as_deref(),
            Some("2.0")
        );
        assert_eq!(
            plugin_toml_contract("# contract = \"9\"\nentry = \"init.js\"\n"),
            None
        );
        let gate_check = |s: &str| parse_version_str(s);
        assert!(!stub_allowed_for(
            gate_check("0.1.0-preview.6").as_ref(),
            false
        ));
        assert!(!stub_allowed_for(gate_check("0.2.0").as_ref(), false));
        assert!(stub_allowed_for(
            gate_check("0.1.0-preview.5").as_ref(),
            false
        ));
        assert!(stub_allowed_for(None, false));
        assert!(stub_allowed_for(gate_check("0.2.0").as_ref(), true));
        assert!(log_line_is_plugin_failure(
            "level=WARN message=\"failed to load plugin\""
        ));
        assert!(!log_line_is_plugin_failure("level=INFO watcher started"));
    }

    #[test]
    fn pick_asset_prefers_exact_platform() {
        let names: Vec<String> = [
            "opencode-native-0.1.0-x86_64-pc-windows-msvc.tar.gz",
            "opencode-native-0.1.0-x86_64-unknown-linux-gnu.tar.gz",
            "opencode-native-0.1.0-aarch64-apple-darwin.tar.gz",
            "SHA256SUMS",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let picked = pick_asset_name(&names, "0.1.0").unwrap();
        assert_eq!(picked, asset_filename("0.1.0"));
    }

    #[test]
    fn pick_asset_exact_only_rejects_fallback() {
        #[cfg(windows)]
        let fake = "opencode-native-0.1.0-windows-x86_64-baseline.tar.gz";
        #[cfg(target_os = "macos")]
        let fake = "opencode-native-0.1.0-darwin-x86_64-baseline.tar.gz";
        #[cfg(target_os = "linux")]
        let fake = "opencode-native-0.1.0-linux-x86_64-baseline.tar.gz";
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        let fake = "opencode-native-0.1.0-other.tar.gz";
        assert_ne!(fake, asset_filename("0.1.0"));
        assert!(pick_asset_name(&[fake.to_string()], "0.1.0").is_none());
    }

    #[test]
    fn releases_page_url_includes_page_param() {
        assert!(releases_page_url(1).contains("per_page=100"));
        assert!(releases_page_url(1).contains("page=1"));
        assert!(releases_page_url(3).contains("page=3"));
    }

    #[test]
    fn baseline_action_cases() {
        use BaselineAction::*;
        assert_eq!(
            baseline_action(Some(("a", "b")), Some(("a", "b")), true),
            Keep
        );
        assert_eq!(
            baseline_action(Some(("a", "b")), Some(("a", "x")), true),
            Mismatch
        );
        assert_eq!(baseline_action(Some(("a", "b")), None, false), Create);
        assert_eq!(baseline_action(Some(("a", "b")), None, true), Mismatch);
        assert_eq!(baseline_action(None, Some(("a", "b")), true), Unavailable);
        assert_eq!(baseline_action(None, None, false), Unavailable);
    }

    #[test]
    fn polish_line_maps_status_prefixes() {
        assert_eq!(polish_line("PASS hello"), "\u{2713} PASS   hello");
        assert_eq!(polish_line("WARN hello"), "! WARN   hello");
        assert_eq!(polish_line("FAIL hello"), "\u{2717} FAIL   hello");
        assert_eq!(
            polish_line("PASS without trailing"),
            "\u{2713} PASS   without trailing"
        );
        assert_eq!(
            polish_line("plugins scan: has-tui=2"),
            "plugins scan: has-tui=2"
        );
        assert_eq!(polish_line("PASS"), "PASS");
    }

    #[test]
    fn field_row_alignment() {
        assert_eq!(field_row("bin_dir:", 12, "x"), "bin_dir:    x");
        assert_eq!(field_row("last_check_file:", 16, "y"), "last_check_file:y");
    }

    #[test]
    fn staleness_decision() {
        let now: i64 = 1_000_000;
        assert!(is_stale(None, now));
        assert!(is_stale(Some(now - 20 * 60 * 60), now));
        assert!(is_stale(Some(now - 20 * 60 * 60 - 1), now));
        assert!(!is_stale(Some(now - 20 * 60 * 60 + 1), now));
        assert!(!is_stale(Some(now), now));
    }

    #[test]
    fn bun_respect_set_absolute() {
        let cand = vec![(PathBuf::from("cand.exe"), true)];
        let val = r"C:\Users\nathan\scoop\apps\bun\current\bun.exe".to_string();
        assert_eq!(
            decide_bun(Some(val.clone()), &cand),
            BunDecision::Respect(val)
        );
    }

    #[test]
    fn bun_respect_set_relative_no_injection() {
        let cand = vec![(PathBuf::from("cand.exe"), true)];
        assert_eq!(
            decide_bun(Some(r"relative\bun.exe".to_string()), &cand),
            BunDecision::Respect(r"relative\bun.exe".to_string())
        );
    }

    #[test]
    fn bun_empty_string_treated_as_unset() {
        let cand = vec![(PathBuf::from("cand.exe"), true)];
        assert_eq!(
            decide_bun(Some(String::new()), &cand),
            BunDecision::Inject(PathBuf::from("cand.exe"))
        );
    }

    #[test]
    fn bun_inject_first_existing() {
        let cand = vec![
            (PathBuf::from("missing.exe"), false),
            (PathBuf::from("found.exe"), true),
            (PathBuf::from("later.exe"), true),
        ];
        assert_eq!(
            decide_bun(None, &cand),
            BunDecision::Inject(PathBuf::from("found.exe"))
        );
    }

    #[test]
    fn bun_none_found() {
        let cand = vec![(PathBuf::from("a.exe"), false)];
        assert_eq!(decide_bun(None, &cand), BunDecision::NoBun);
        assert_eq!(decide_bun(Some(String::new()), &[]), BunDecision::NoBun);
    }

    #[test]
    fn bun_highest_versioned_name() {
        let names = vec![
            "current".to_string(),
            "1.4.5".to_string(),
            "1.3.14".to_string(),
            "junk".to_string(),
            "1.10.0".to_string(),
        ];
        assert_eq!(highest_versioned_name(&names), Some("1.10.0".to_string()));
        assert_eq!(highest_versioned_name(&["current".to_string()]), None);
    }

    #[test]
    fn compat_decision_cases() {
        assert_eq!(
            compat_decision("x", false, true, true, false),
            CompatDecision::SkipNotPlugin
        );
        assert_eq!(
            compat_decision("x", true, true, false, false),
            CompatDecision::HasTui
        );
        assert_eq!(
            compat_decision("x", true, false, true, true),
            CompatDecision::HasTui
        );
        assert_eq!(
            compat_decision("x", true, false, false, false),
            CompatDecision::WouldStub
        );
        assert_eq!(
            compat_decision("x", true, false, false, true),
            CompatDecision::WouldStubCheck
        );
        assert_eq!(
            compat_decision("x", false, false, false, true),
            CompatDecision::SkipNotPlugin
        );
    }

    #[test]
    fn stub_content_exact() {
        let expected = "import { Plugin } from \"@opencode/plugin/tui\"\n\nexport default Plugin.define({\n  id: \"fake-server\",\n  setup: async () => {},\n})\n";
        assert_eq!(stub_content("fake-server"), expected);
    }

    #[test]
    fn stub_content_id_escaping() {
        let name = "a\"b\\c";
        let expected = "import { Plugin } from \"@opencode/plugin/tui\"\n\nexport default Plugin.define({\n  id: \"a\\\"b\\\\c\",\n  setup: async () => {},\n})\n";
        assert_eq!(stub_content(name), expected);
    }

    #[test]
    fn jsonc_plugins_extractor() {
        let text = "// \"plugins\": [\"commented@9.9.9\"]\n/* \"plugins\": [\"blocked@9.9.9\"] */\n{\n  \"theme\": \"a ] bracket // not a comment\",\n  \"plugins\": [\n    \"fake-server-only@1.0.0\", // trailing comment\n    \"weird]name@1.0.0\",\n    \"oc-title@0.3.1\",\n  ],\n}\n";
        assert_eq!(
            extract_plugins_specs(text),
            vec![
                "fake-server-only@1.0.0".to_string(),
                "weird]name@1.0.0".to_string(),
                "oc-title@0.3.1".to_string()
            ]
        );
        assert!(extract_plugins_specs("{}").is_empty());
        assert!(extract_plugins_specs("").is_empty());
    }

    #[test]
    fn plugin_spec_parse() {
        assert_eq!(
            parse_plugin_spec("@scope/name@1.2.3"),
            ("@scope/name".to_string(), Some("1.2.3".to_string()))
        );
        assert_eq!(
            parse_plugin_spec("oc-title@0.3.1"),
            ("oc-title".to_string(), Some("0.3.1".to_string()))
        );
        assert_eq!(
            parse_plugin_spec("oc-title"),
            ("oc-title".to_string(), None)
        );
        assert_eq!(
            parse_plugin_spec("@scope/name"),
            ("@scope/name".to_string(), None)
        );
        assert_eq!(parse_plugin_spec("name@"), ("name@".to_string(), None));
    }

    #[test]
    fn pkg_exports_tui_detection() {
        assert!(
            pkg_has_tui_export("{\"exports\":{\".\":\"./index.js\",\"./tui\":\"./ui.js\"}}")
                .unwrap()
        );
        assert!(!pkg_has_tui_export("{\"exports\":{\".\":\"./index.js\"}}").unwrap());
        assert!(!pkg_has_tui_export("{\"name\":\"x\"}").unwrap());
        assert!(pkg_has_tui_export("{not json").is_err());
    }
    #[test]
    fn hash_hex_known_vector() {
        assert_eq!(
            hash_hex_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    struct TempRoot(PathBuf);

    impl std::ops::Deref for TempRoot {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_paths(tag: &str) -> (TempRoot, Paths) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = stub_tmp_seq();
        let root = env::temp_dir().join(format!(
            "opencode3-zephyr-{}-{}-{}-{}",
            tag,
            std::process::id(),
            nanos,
            n
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let paths = Paths {
            plugins_dir: root.join("plugins"),
            install_dir: root.join("install"),
            state_dir: root.join("state"),
            backups_dir: root.join("backups"),
            bin_dir: root.join("bin"),
            root: root.clone(),
        };
        (TempRoot(root), paths)
    }

    fn ver(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    fn try_symlink_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link).is_ok()
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            false
        }
    }

    fn try_symlink_file(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            false
        }
    }

    // E1
    #[test]
    fn shim_copy_replaces_symlink_without_touching_target() {
        let (root, paths) = temp_paths("e1-symlink");
        fs::create_dir_all(&paths.bin_dir).unwrap();
        let src = root.join("wrapper-src");
        fs::write(&src, b"new-shim-bytes").unwrap();
        let target = paths.bin_dir.join("real-file");
        fs::write(&target, b"original-target-bytes").unwrap();
        let dst = paths.bin_dir.join("opencode3-link");
        if !try_symlink_file(&target, &dst) {
            return;
        }
        assert!(!same_file(&src, &dst));
        copy_file_atomic(&src, &dst).unwrap();
        assert_eq!(
            fs::read(&target).unwrap().as_slice(),
            b"original-target-bytes"
        );
        assert!(!fs::symlink_metadata(&dst).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&dst).unwrap().as_slice(), b"new-shim-bytes");
        let leftovers: Vec<_> = fs::read_dir(&paths.bin_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {:?}", leftovers);
    }

    #[test]
    fn shim_copy_replaces_hardlink_without_touching_original() {
        let (root, paths) = temp_paths("e1-hardlink");
        fs::create_dir_all(&paths.bin_dir).unwrap();
        let src = root.join("wrapper-src");
        fs::write(&src, b"new-shim-bytes").unwrap();
        let original = paths.bin_dir.join("real-file");
        fs::write(&original, b"original-target-bytes").unwrap();
        let dst = paths.bin_dir.join("opencode3-hard");
        if fs::hard_link(&original, &dst).is_err() {
            return;
        }
        #[cfg(unix)]
        assert!(same_file(&original, &dst));
        copy_file_atomic(&src, &dst).unwrap();
        assert_eq!(
            fs::read(&original).unwrap().as_slice(),
            b"original-target-bytes"
        );
        assert_eq!(fs::read(&dst).unwrap().as_slice(), b"new-shim-bytes");
    }

    #[test]
    fn shim_same_file_follows_symlink_and_matches_self() {
        let (root, paths) = temp_paths("e1-same");
        fs::create_dir_all(&paths.bin_dir).unwrap();
        let real = paths.bin_dir.join("opencode3.exe");
        fs::write(&real, b"bin").unwrap();
        assert!(same_file(&real, &real));
        assert!(!same_file(&real, &root.join("missing.exe")));
        let link = paths.bin_dir.join("alias.exe");
        if try_symlink_file(&real, &link) {
            assert!(same_file(&real, &link));
        }
    }

    // E2
    #[test]
    fn doctor_mismatch_warns_and_keeps_baseline() {
        let (_root, paths) = temp_paths("e2");
        fs::create_dir_all(&paths.bin_dir).unwrap();
        fs::create_dir_all(&paths.state_dir).unwrap();
        fs::write(paths.original_exe(), b"tampered-one").unwrap();
        fs::write(paths.original2_exe(), b"tampered-two").unwrap();
        let baseline_text = serde_json::to_string_pretty(&json!({
            "opencodeHash": "aaaa",
            "opencode2Hash": "bbbb",
            "recordedAt": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        fs::write(paths.baseline_file(), &baseline_text).unwrap();
        let heal = heal_originals_baseline_lines(&paths);
        assert!(
            heal.iter()
                .any(|l| l.starts_with("! WARN") && l.contains("mismatch")),
            "heal lines: {:?}",
            heal
        );
        assert!(
            !heal.iter().any(|l| l.starts_with('↻')),
            "must not heal on mismatch: {:?}",
            heal
        );
        assert_eq!(
            fs::read_to_string(paths.baseline_file()).unwrap(),
            baseline_text
        );
        let lines = originals_lines(&paths, false);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("WARN originals mismatch")),
            "lines: {:?}",
            lines
        );
    }

    // E3 + E15
    #[test]
    fn check_status_and_stamp_only_when_up_to_date() {
        let v1 = ver("0.1.0");
        let v2 = ver("0.2.0");
        assert_eq!(check_status(Some(&v1), true, &v1), "UP-TO-DATE");
        assert_eq!(check_status(Some(&v1), false, &v1), "UPDATE AVAILABLE");
        assert_eq!(check_status(Some(&v1), true, &v2), "UPDATE AVAILABLE");
        assert_eq!(check_status(None, true, &v1), "NOT INSTALLED");

        let (_root, paths) = temp_paths("e3");
        assert_eq!(stamp_check_result(&paths, "UPDATE AVAILABLE"), None);
        assert!(!paths.last_check_file().exists());
        assert_eq!(stamp_check_result(&paths, "NOT INSTALLED"), None);
        assert!(!paths.last_check_file().exists());
        assert_eq!(stamp_check_result(&paths, "UP-TO-DATE"), None);
        assert!(paths.last_check_file().exists());
        assert!(read_last_check(&paths).is_some());
    }

    #[test]
    fn check_stamp_failure_warns_without_failing() {
        let (_root, paths) = temp_paths("e15");
        fs::create_dir_all(paths.last_check_file()).unwrap();
        let warn = stamp_check_result(&paths, "UP-TO-DATE").expect("expected stamp warning");
        assert!(warn.starts_with("! WARN"), "warn line: {}", warn);
        assert!(
            warn.contains("stamp last-check failed"),
            "warn line: {}",
            warn
        );
    }

    // E4
    #[test]
    fn lock_release_requires_matching_token() {
        let (_root, paths) = temp_paths("e4");
        fs::create_dir_all(&paths.state_dir).unwrap();
        let foreign = "999999 1 foreign-token\n";
        fs::write(paths.lock_file(), foreign).unwrap();
        release_lock(&paths, "our-token");
        assert!(paths.lock_file().exists());
        assert_eq!(fs::read_to_string(paths.lock_file()).unwrap(), foreign);
        release_lock(&paths, "foreign-token");
        assert!(!paths.lock_file().exists());
        release_lock(&paths, "missing-lock-is-noop");
    }

    #[test]
    fn lock_acquire_writes_pid_and_token() {
        let (_root, paths) = temp_paths("e4b");
        let token = acquire_lock(&paths).unwrap().expect("lock acquired");
        let text = fs::read_to_string(paths.lock_file()).unwrap();
        let parts: Vec<&str> = text.split_whitespace().collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], std::process::id().to_string());
        assert_eq!(parts[2], token);
        assert!(acquire_lock(&paths).unwrap().is_none());
        release_lock(&paths, "wrong-token");
        assert!(paths.lock_file().exists());
        release_lock(&paths, &token);
        assert!(!paths.lock_file().exists());
    }

    #[test]
    fn lock_stale_steal_respects_two_hour_boundary() {
        let (_root, paths) = temp_paths("e4c");
        fs::create_dir_all(&paths.state_dir).unwrap();
        let fresh = format!("1 {} fresh-token\n", now_unix() - 7000);
        fs::write(paths.lock_file(), fresh).unwrap();
        assert!(acquire_lock(&paths).unwrap().is_none());
        let stale = format!("1 {} stale-token\n", now_unix() - 8000);
        fs::write(paths.lock_file(), stale).unwrap();
        let token = acquire_lock(&paths).unwrap().expect("stale lock stolen");
        assert_ne!(token, "stale-token");
        let text = fs::read_to_string(paths.lock_file()).unwrap();
        assert_eq!(text.split_whitespace().nth(2), Some(token.as_str()));
    }

    // E5
    fn fake_release(version: &str) -> ReleaseInfo {
        ReleaseInfo {
            version_str: version.to_string(),
            version: ver(version),
            asset_name: format!("opencode-native-{}-test.tar.gz", version),
            asset_url: "http://127.0.0.1:9/never".to_string(),
            asset_digest: Some("00".to_string()),
            sha_url: None,
        }
    }

    #[test]
    fn update_report_deferred_is_never_up_to_date() {
        let v1 = ver("0.1.0");
        let v2 = ver("0.2.0");
        assert_eq!(
            update_report(MaintainStatus::Deferred, Some(&v1), Some(&v1)),
            UpdateReport::Deferred
        );
        assert_eq!(
            update_report(MaintainStatus::Failed, Some(&v1), Some(&v1)),
            UpdateReport::Failed
        );
        assert_eq!(
            update_report(MaintainStatus::UpToDate, Some(&v1), Some(&v1)),
            UpdateReport::UpToDate(v1.clone())
        );
        assert_eq!(
            update_report(MaintainStatus::Updated, Some(&v1), Some(&v2)),
            UpdateReport::Updated(v1.clone(), v2.clone())
        );
        assert_eq!(
            update_report(MaintainStatus::Updated, None, Some(&v2)),
            UpdateReport::Installed(v2.clone())
        );
        assert_eq!(
            update_report(MaintainStatus::Updated, Some(&v1), None),
            UpdateReport::Unavailable
        );
        assert_eq!(
            update_report(MaintainStatus::UpToDate, Some(&v1), Some(&v2)),
            UpdateReport::Updated(v1.clone(), v2.clone())
        );
        assert_eq!(
            update_report(MaintainStatus::UpToDate, None, Some(&v2)),
            UpdateReport::Installed(v2.clone())
        );
        assert_eq!(
            update_report(MaintainStatus::Updated, Some(&v1), Some(&v1)),
            UpdateReport::Repaired(v1.clone())
        );
    }

    #[test]
    fn update_report_updated_same_version_is_repaired_not_up_to_date() {
        let v1 = ver("0.1.0");
        let report = update_report(MaintainStatus::Updated, Some(&v1), Some(&v1));
        assert_ne!(report, UpdateReport::UpToDate(v1.clone()));
        assert_eq!(report, UpdateReport::Repaired(v1.clone()));
    }

    #[test]
    fn maintain_with_held_lock_defers_and_keeps_foreign_lock() {
        let (_root, paths) = temp_paths("e5");
        fs::create_dir_all(&paths.state_dir).unwrap();
        let foreign = format!("999999 {} foreign-token\n", now_unix());
        fs::write(paths.lock_file(), &foreign).unwrap();
        let status = run_maintain(&paths, Some(fake_release("9.9.9")));
        assert_eq!(status, MaintainStatus::Deferred);
        assert_eq!(fs::read_to_string(paths.lock_file()).unwrap(), foreign);
        assert!(!paths.install_dir.exists());
        let names: Vec<_> = fs::read_dir(&paths.state_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            !names.iter().any(|n| n.starts_with("staging-")),
            "deferred maintain must not create staging: {:?}",
            names
        );
        assert!(
            names.contains(&"wrapper.log".to_string()),
            "names: {:?}",
            names
        );
        assert_eq!(
            update_report(status, Some(&ver("0.1.0")), Some(&ver("0.1.0"))),
            UpdateReport::Deferred
        );
    }

    // E6
    fn spawn_http_server(
        stall_body: bool,
    ) -> (
        String,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = if stall_body {
                "partial-body"
            } else {
                "complete-body"
            };
            let declared_len = if stall_body { 100 } else { body.len() };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                declared_len, body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            if stall_body {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
        });
        (format!("http://{}/asset", addr), tx, handle)
    }

    fn short_timeout_agent() -> ureq::Agent {
        let config = ureq::config::Config::builder()
            .proxy(None)
            .timeout_connect(Some(Duration::from_millis(500)))
            .timeout_recv_response(Some(Duration::from_millis(500)))
            .timeout_recv_body(Some(Duration::from_millis(200)))
            .timeout_per_call(Some(Duration::from_millis(800)))
            .build();
        ureq::Agent::new_with_config(config)
    }

    #[test]
    fn http_body_timeout_errors_promptly_on_stalled_get() {
        let (url, tx, handle) = spawn_http_server(true);
        let started = std::time::Instant::now();
        let res = http_get_string_with(&short_timeout_agent(), &url);
        let elapsed = started.elapsed();
        let _ = tx.send(());
        handle.join().unwrap();
        assert!(
            res.is_err(),
            "stalled body unexpectedly succeeded: {:?}",
            res
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "stalled body took {:?} to time out",
            elapsed
        );
    }

    #[test]
    fn http_body_timeout_errors_promptly_on_stalled_download() {
        let (root, _paths) = temp_paths("e6");
        let dest = root.join("asset.bin");
        let (url, tx, handle) = spawn_http_server(true);
        let started = std::time::Instant::now();
        let res = http_download_with(&short_timeout_agent(), &url, &dest);
        let elapsed = started.elapsed();
        let _ = tx.send(());
        handle.join().unwrap();
        assert!(res.is_err(), "stalled download unexpectedly succeeded");
        assert!(
            elapsed < Duration::from_secs(3),
            "stalled download took {:?} to time out",
            elapsed
        );
    }

    #[test]
    fn http_short_timeouts_allow_complete_body() {
        let (root, _paths) = temp_paths("e6ok");
        let agent = short_timeout_agent();
        let (url, tx, handle) = spawn_http_server(false);
        let text = http_get_string_with(&agent, &url).unwrap();
        assert_eq!(text, "complete-body");
        let _ = tx.send(());
        handle.join().unwrap();
        let dest = root.join("ok.bin");
        let (url2, tx2, handle2) = spawn_http_server(false);
        http_download_with(&agent, &url2, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap().as_slice(), b"complete-body");
        let _ = tx2.send(());
        handle2.join().unwrap();
    }

    // E7
    #[test]
    fn bun_lines_warn_when_absolute_env_missing() {
        let missing = if cfg!(windows) {
            r"C:\opencode3-zephyr-no-such-dir\bun.exe".to_string()
        } else {
            "/opencode3-zephyr-no-such-dir/bun".to_string()
        };
        let lines = bun_lines_with(Some(missing.clone()), &[]);
        let joined = lines.join("\n");
        assert!(joined.contains("bun effective source: env"), "{}", joined);
        assert!(joined.contains("WARN OPENCODE_BUN missing"), "{}", joined);
        assert!(joined.contains(&missing), "{}", joined);
    }

    #[test]
    fn bun_lines_relative_and_existing_absolute() {
        let rel = bun_lines_with(Some("relative/bun.exe".to_string()), &[]);
        let rel_joined = rel.join("\n");
        assert!(
            rel_joined.contains("WARN OPENCODE_BUN set but relative"),
            "{}",
            rel_joined
        );
        assert!(
            !rel_joined.contains("WARN OPENCODE_BUN missing"),
            "{}",
            rel_joined
        );

        let (root, _paths) = temp_paths("e7");
        let existing = root.join("bun-real");
        fs::write(&existing, b"bin").unwrap();
        let abs = bun_lines_with(Some(existing.display().to_string()), &[]);
        let abs_joined = abs.join("\n");
        assert!(!abs_joined.contains("WARN"), "{}", abs_joined);
    }

    // E8
    #[test]
    fn compat_skips_symlinked_plugin_dir() {
        let (root, paths) = temp_paths("e8");
        let plugins = paths.plugins_dir.clone();
        fs::create_dir_all(plugins.join("good")).unwrap();
        fs::write(plugins.join("good").join("index.js"), "// server only").unwrap();
        let external = root.join("external-plugin");
        fs::create_dir_all(&external).unwrap();
        fs::write(external.join("index.js"), "// outside").unwrap();
        let link = plugins.join("evil");
        if !try_symlink_dir(&external, &link) {
            return;
        }
        assert!(!plugin_dir_within_root(&plugins, &link));
        assert!(plugin_dir_within_root(&plugins, &plugins.join("good")));
        let scans = scan_plugins(&plugins, false).unwrap();
        let evil = scans.iter().find(|s| s.name == "evil").unwrap();
        assert!(
            evil.skip_reason
                .as_deref()
                .unwrap_or("")
                .contains("symlink"),
            "evil scan: {:?}",
            evil.skip_reason
        );
        let code = do_compat(&paths, &["--stub".to_string()]);
        assert_eq!(code, 0);
        assert!(
            !external.join("tui.js").exists(),
            "compat wrote through symlinked plugin dir"
        );
        assert!(
            plugins.join("good").join("tui.js").exists(),
            "normal plugin should still be stubbed"
        );
    }

    // E10
    #[test]
    fn swap_defers_when_process_starts_before_swap() {
        let (root, paths) = temp_paths("e10a");
        fs::create_dir_all(&paths.install_dir).unwrap();
        fs::write(paths.install_dir.join("marker.txt"), "old-install").unwrap();
        let swap_source = root.join("staged-new");
        fs::create_dir_all(&swap_source).unwrap();
        fs::write(swap_source.join("marker.txt"), "new-install").unwrap();
        let staging_base = root.join("staging-test");
        fs::create_dir_all(&staging_base).unwrap();
        let mut calls = 0;
        let status = swap_into_install(
            &paths,
            &staging_base,
            &swap_source,
            "0.1.0",
            &ver("9.9.9"),
            || {
                calls += 1;
                true
            },
        );
        assert_eq!(status, MaintainStatus::Deferred);
        assert_eq!(calls, 1);
        assert_eq!(
            fs::read_to_string(paths.install_dir.join("marker.txt")).unwrap(),
            "old-install"
        );
        assert_eq!(
            fs::read_to_string(swap_source.join("marker.txt")).unwrap(),
            "new-install"
        );
        assert!(!paths.backups_dir.exists());
        assert!(!staging_base.exists());
    }

    #[test]
    fn swap_proceeds_when_probe_false_and_rolls_back_without_valid_exe() {
        let (root, paths) = temp_paths("e10b");
        fs::create_dir_all(&paths.install_dir).unwrap();
        fs::write(paths.install_dir.join("marker.txt"), "old-install").unwrap();
        let swap_source = root.join("staged-new");
        fs::create_dir_all(&swap_source).unwrap();
        fs::write(swap_source.join("marker.txt"), "new-install").unwrap();
        let staging_base = root.join("staging-test");
        fs::create_dir_all(&staging_base).unwrap();
        let mut calls = 0;
        let status = swap_into_install(
            &paths,
            &staging_base,
            &swap_source,
            "0.1.0",
            &ver("9.9.9"),
            || {
                calls += 1;
                false
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(status, MaintainStatus::Failed);
        assert_eq!(
            fs::read_to_string(paths.install_dir.join("marker.txt")).unwrap(),
            "old-install"
        );
        assert!(!staging_base.exists());
    }

    // E11
    #[test]
    fn exit_code_from_status_plain_exit() {
        let status = if cfg!(windows) {
            Command::new("cmd").args(["/C", "exit 7"]).status().unwrap()
        } else {
            Command::new("sh").args(["-c", "exit 7"]).status().unwrap()
        };
        assert_eq!(exit_code_from_status(&status), 7);
    }

    #[cfg(unix)]
    #[test]
    fn exit_code_from_status_signal_is_128_plus_signal() {
        let status = Command::new("sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .unwrap();
        assert_eq!(status.code(), None);
        assert_eq!(exit_code_from_status(&status), 128 + 15);
    }

    // E12
    #[test]
    fn stub_write_failure_leaves_no_partial_file() {
        let (_root, paths) = temp_paths("e12");
        let plugin = paths.plugins_dir.join("server-only");
        fs::create_dir_all(&plugin).unwrap();
        let stub = plugin.join("tui.js");
        let res = write_stub_new_with(&stub, "server-only", |f, bytes| {
            f.write_all(&bytes[..12])?;
            Err(std::io::Error::other("injected write failure"))
        });
        assert!(res.is_err());
        assert!(!stub.exists(), "partial tui.js left behind");
        let names: Vec<_> = fs::read_dir(&plugin)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.is_empty(), "temp file left behind: {:?}", names);
    }

    #[test]
    fn stub_write_success_is_complete_and_keeps_existing() {
        let (_root, paths) = temp_paths("e12b");
        let plugin = paths.plugins_dir.join("server-only");
        fs::create_dir_all(&plugin).unwrap();
        let stub = plugin.join("tui.js");
        assert!(write_stub_new(&stub, "server-only").unwrap());
        assert_eq!(
            fs::read_to_string(&stub).unwrap(),
            stub_content("server-only")
        );
        let names: Vec<_> = fs::read_dir(&plugin)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["tui.js".to_string()]);
        fs::write(&stub, "existing-tui").unwrap();
        assert!(!write_stub_new(&stub, "server-only").unwrap());
        assert_eq!(fs::read_to_string(&stub).unwrap(), "existing-tui");
    }

    // E14
    #[test]
    fn extra_args_rejected_with_usage_exit_2() {
        let (_root, paths) = temp_paths("e14");
        let cases: Vec<Vec<String>> = vec![
            vec!["version".to_string(), "extra".to_string()],
            vec!["maintain".to_string(), "extra".to_string()],
            vec!["check".to_string(), "extra".to_string()],
            vec!["update".to_string(), "extra".to_string()],
            vec!["selftest".to_string(), "extra".to_string()],
            vec!["install-shim".to_string(), "extra".to_string()],
            vec!["doctor".to_string(), "--bogus".to_string()],
            vec!["compat".to_string(), "--bogus".to_string()],
        ];
        for args in &cases {
            assert_eq!(dispatch(&paths, args), 2, "args {:?}", args);
        }
        assert_eq!(dispatch(&paths, &["version".to_string()]), 0);
    }

    // E9
    fn staging_name(pid: u32, secs: i64, micros: u64) -> String {
        format!("staging-{}-{}-{}", pid, secs, micros)
    }

    fn fake_release_url(version: &str, url: &str) -> ReleaseInfo {
        ReleaseInfo {
            version_str: version.to_string(),
            version: ver(version),
            asset_name: format!("opencode-native-{}-test.tar.gz", version),
            asset_url: url.to_string(),
            asset_digest: Some("00".to_string()),
            sha_url: None,
        }
    }

    #[test]
    fn real_cross_volume_swap_updates_and_backs_up() {
        let alt = match env::var_os("OPENCODE3_TEST_ALT_ROOT") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => return,
        };
        let _ = fs::remove_dir_all(&alt);
        let (_root, mut paths) = temp_paths("e9-real");
        paths.state_dir = alt.join("state");
        paths.backups_dir = alt.join("backups");
        fs::create_dir_all(&paths.state_dir).unwrap();
        fs::create_dir_all(&paths.backups_dir).unwrap();
        fs::create_dir_all(&paths.install_dir).unwrap();
        fs::write(paths.install_dir.join("marker.txt"), "old-install").unwrap();
        let staging_base = paths
            .state_dir
            .join(staging_name(std::process::id(), now_unix(), 1));
        let swap_source = staging_base.join("unpacked");
        fs::create_dir_all(&swap_source).unwrap();
        fs::write(swap_source.join("marker.txt"), "new-install").unwrap();
        let status = swap_into_install_with(
            &paths,
            &staging_base,
            &swap_source,
            "v0.1.0",
            &ver("9.9.9"),
            || false,
            &mut |a, b| fs::rename(a, b),
            &mut |_p: &Path| Some((ver("9.9.9"), "opencode-native v9.9.9".to_string())),
        );
        let log = fs::read_to_string(paths.log_file()).unwrap_or_default();
        assert_eq!(
            status,
            MaintainStatus::Updated,
            "cross-volume swap status; log:\n{}",
            log
        );
        assert_eq!(
            fs::read_to_string(paths.install_dir.join("marker.txt")).unwrap(),
            "new-install"
        );
        let backups: Vec<PathBuf> = fs::read_dir(&paths.backups_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(backups.len(), 1, "backups: {:?}", backups);
        assert_eq!(
            fs::read_to_string(backups[0].join("marker.txt")).unwrap(),
            "old-install"
        );
        assert!(!staging_base.exists(), "staging not cleaned");
        let _ = fs::remove_dir_all(&alt);
    }

    // E13
    #[test]
    fn maintain_prunes_stale_staging_before_download() {
        let (_root, paths) = temp_paths("e13-regress");
        fs::create_dir_all(&paths.state_dir).unwrap();
        let stale = paths
            .state_dir
            .join(staging_name(999_999, now_unix() - 3 * 60 * 60, 42));
        fs::create_dir_all(stale.join("unpacked")).unwrap();
        fs::write(stale.join("unpacked").join("junk.bin"), b"junk").unwrap();
        let rel = fake_release_url("9.9.9", "http://127.0.0.1:70000/never");
        let status = run_maintain(&paths, Some(rel));
        assert_eq!(status, MaintainStatus::Failed);
        assert!(
            !stale.exists(),
            "stale staging dir left behind after maintain: {}",
            stale.display()
        );
    }

    #[test]
    fn maintain_with_held_lock_leaves_stale_staging_untouched() {
        let (_root, paths) = temp_paths("e13-lock");
        fs::create_dir_all(&paths.state_dir).unwrap();
        let stale = paths
            .state_dir
            .join(staging_name(999_999, now_unix() - 3 * 60 * 60, 7));
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("junk.bin"), b"junk").unwrap();
        let foreign = format!("999999 {} foreign-token\n", now_unix());
        fs::write(paths.lock_file(), &foreign).unwrap();
        let rel = fake_release_url("9.9.9", "http://127.0.0.1:70000/never");
        let status = run_maintain(&paths, Some(rel));
        assert_eq!(status, MaintainStatus::Deferred);
        assert!(stale.exists(), "deferred run must not prune staging");
        assert_eq!(fs::read_to_string(paths.lock_file()).unwrap(), foreign);
    }

    fn exdev_error() -> std::io::Error {
        #[cfg(windows)]
        let code = 17;
        #[cfg(not(windows))]
        let code = 18;
        std::io::Error::from_raw_os_error(code)
    }

    fn exdev_rename(_src: &Path, _dst: &Path) -> std::io::Result<()> {
        Err(exdev_error())
    }

    fn swap_fixture(tag: &str) -> (TempRoot, Paths, PathBuf, PathBuf) {
        let (root, paths) = temp_paths(tag);
        fs::create_dir_all(&paths.install_dir).unwrap();
        fs::write(paths.install_dir.join("marker.txt"), "old-install").unwrap();
        fs::create_dir_all(paths.install_dir.join("sub")).unwrap();
        fs::write(paths.install_dir.join("sub").join("old.bin"), b"old-nested").unwrap();
        let staging_base = paths
            .state_dir
            .join(staging_name(std::process::id(), now_unix(), 3));
        let swap_source = staging_base.join("unpacked");
        fs::create_dir_all(&swap_source).unwrap();
        fs::write(swap_source.join("marker.txt"), "new-install").unwrap();
        fs::write(swap_source.join("new.bin"), b"new-nested").unwrap();
        (root, paths, staging_base, swap_source)
    }

    fn backup_entries(paths: &Paths) -> Vec<PathBuf> {
        match fs::read_dir(&paths.backups_dir) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn cross_device_error_detection() {
        #[cfg(windows)]
        {
            assert!(is_cross_device_error(&std::io::Error::from_raw_os_error(
                17
            )));
            assert!(!is_cross_device_error(&std::io::Error::from_raw_os_error(
                18
            )));
        }
        #[cfg(unix)]
        {
            assert!(is_cross_device_error(&std::io::Error::from_raw_os_error(
                18
            )));
            assert!(!is_cross_device_error(&std::io::Error::from_raw_os_error(
                17
            )));
        }
        assert!(is_cross_device_error(&std::io::Error::from(
            std::io::ErrorKind::CrossesDevices
        )));
        assert!(!is_cross_device_error(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        assert!(!is_cross_device_error(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn swap_exdev_updates_and_backs_up_old_install() {
        let (_root, paths, staging_base, swap_source) = swap_fixture("e9a");
        let mut probe_calls = 0;
        let status = swap_into_install_with(
            &paths,
            &staging_base,
            &swap_source,
            "v0.1.0",
            &ver("9.9.9"),
            || false,
            &mut exdev_rename,
            &mut |_p: &Path| {
                probe_calls += 1;
                Some((ver("9.9.9"), "opencode-native v9.9.9".to_string()))
            },
        );
        assert_eq!(status, MaintainStatus::Updated);
        assert_eq!(probe_calls, 1);
        assert_eq!(
            fs::read_to_string(paths.install_dir.join("marker.txt")).unwrap(),
            "new-install"
        );
        assert_eq!(
            fs::read(paths.install_dir.join("new.bin"))
                .unwrap()
                .as_slice(),
            b"new-nested"
        );
        assert!(!swap_source.exists(), "swap source left behind");
        let backups = backup_entries(&paths);
        assert_eq!(backups.len(), 1, "backups: {:?}", backups);
        assert_eq!(
            fs::read_to_string(backups[0].join("marker.txt")).unwrap(),
            "old-install"
        );
        assert_eq!(
            fs::read(backups[0].join("sub").join("old.bin"))
                .unwrap()
                .as_slice(),
            b"old-nested"
        );
        assert!(!staging_base.exists(), "staging_base not cleaned");
    }

    #[test]
    fn swap_exdev_rolls_back_on_probe_failure() {
        let (_root, paths, staging_base, swap_source) = swap_fixture("e9b");
        let status = swap_into_install_with(
            &paths,
            &staging_base,
            &swap_source,
            "v0.1.0",
            &ver("9.9.9"),
            || false,
            &mut exdev_rename,
            &mut |_p: &Path| Some((ver("0.1.0"), "opencode-native v0.1.0".to_string())),
        );
        assert_eq!(status, MaintainStatus::Failed);
        assert_eq!(
            fs::read_to_string(paths.install_dir.join("marker.txt")).unwrap(),
            "old-install"
        );
        assert_eq!(
            fs::read(paths.install_dir.join("sub").join("old.bin"))
                .unwrap()
                .as_slice(),
            b"old-nested"
        );
        assert!(
            backup_entries(&paths).is_empty(),
            "backup should be restored and gone"
        );
        assert!(!staging_base.exists(), "staging_base not cleaned");
        let log = fs::read_to_string(paths.log_file()).unwrap_or_default();
        assert!(
            log.contains("rollback after post-swap failure: true"),
            "log:\n{}",
            log
        );
    }

    #[test]
    fn swap_exdev_rolls_back_when_install_move_fails() {
        let (_root, paths, staging_base, swap_source) = swap_fixture("e9c");
        let mut calls = 0;
        let mut rename = |_src: &Path, _dst: &Path| -> std::io::Result<()> {
            calls += 1;
            match calls {
                1 => Err(exdev_error()),
                2 => Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected install move failure",
                )),
                _ => Err(exdev_error()),
            }
        };
        let status = swap_into_install_with(
            &paths,
            &staging_base,
            &swap_source,
            "v0.1.0",
            &ver("9.9.9"),
            || false,
            &mut rename,
            &mut |_p: &Path| Some((ver("9.9.9"), "opencode-native v9.9.9".to_string())),
        );
        assert_eq!(status, MaintainStatus::Failed);
        assert_eq!(
            fs::read_to_string(paths.install_dir.join("marker.txt")).unwrap(),
            "old-install"
        );
        assert!(
            backup_entries(&paths).is_empty(),
            "backup should be restored and gone"
        );
        assert!(!staging_base.exists(), "staging_base not cleaned");
        let log = fs::read_to_string(paths.log_file()).unwrap_or_default();
        assert!(
            log.contains("injected install move failure"),
            "log:\n{}",
            log
        );
        assert!(
            log.contains("rollback after install move failure: true"),
            "log:\n{}",
            log
        );
    }

    #[test]
    fn swap_exdev_restore_failure_retains_backup_and_logs_path() {
        let (_root, paths, staging_base, swap_source) = swap_fixture("e9d");
        let mut calls = 0;
        let mut rename = |_src: &Path, _dst: &Path| -> std::io::Result<()> {
            calls += 1;
            match calls {
                4 => Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected restore failure",
                )),
                _ => Err(exdev_error()),
            }
        };
        let status = swap_into_install_with(
            &paths,
            &staging_base,
            &swap_source,
            "v0.1.0",
            &ver("9.9.9"),
            || false,
            &mut rename,
            &mut |_p: &Path| Some((ver("0.1.0"), "opencode-native v0.1.0".to_string())),
        );
        assert_eq!(status, MaintainStatus::Failed);
        let backups = backup_entries(&paths);
        assert_eq!(backups.len(), 1, "backup must be retained: {:?}", backups);
        assert_eq!(
            fs::read_to_string(backups[0].join("marker.txt")).unwrap(),
            "old-install"
        );
        assert!(!paths.install_dir.exists());
        assert!(!staging_base.exists(), "staging_base not cleaned");
        let log = fs::read_to_string(paths.log_file()).unwrap_or_default();
        assert!(
            log.contains("rollback after post-swap failure: false"),
            "log:\n{}",
            log
        );
        assert!(
            log.contains("backup retained at") && log.contains(&backups[0].display().to_string()),
            "log:\n{}",
            log
        );
    }

    #[test]
    fn copy_dir_atomic_copies_tree_modes_and_leaves_src() {
        let (root, _paths) = temp_paths("e9-copy");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("a.txt"), b"alpha").unwrap();
        fs::write(src.join("nested").join("b.bin"), b"beta").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(src.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
            fs::set_permissions(src.join("nested"), fs::Permissions::from_mode(0o750)).unwrap();
        }
        let outcome = copy_dir_atomic(&src, &dst).unwrap();
        assert_eq!(outcome, CopyOutcome::default());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap().as_slice(), b"alpha");
        assert_eq!(
            fs::read(dst.join("nested").join("b.bin"))
                .unwrap()
                .as_slice(),
            b"beta"
        );
        assert_eq!(fs::read(src.join("a.txt")).unwrap().as_slice(), b"alpha");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dst.join("a.txt"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o640
            );
            assert_eq!(
                fs::metadata(dst.join("nested"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o750
            );
        }
        let leftovers: Vec<_> = fs::read_dir(&*root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {:?}", leftovers);
    }

    #[test]
    fn copy_dir_atomic_cleans_temp_when_commit_fails() {
        let (root, _paths) = temp_paths("e9-tmpclean");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub").join("a.txt"), b"alpha").unwrap();
        fs::create_dir_all(dst.join("occupied")).unwrap();
        fs::write(dst.join("occupied").join("keep.txt"), b"keep").unwrap();
        assert!(copy_dir_atomic(&src, &dst).is_err());
        assert_eq!(
            fs::read(dst.join("occupied").join("keep.txt"))
                .unwrap()
                .as_slice(),
            b"keep"
        );
        assert!(!dst.join("sub").exists());
        let leftovers: Vec<_> = fs::read_dir(&*root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {:?}", leftovers);
    }

    #[test]
    fn copy_dir_atomic_does_not_follow_symlinks() {
        let (root, _paths) = temp_paths("e9-symlink");
        let src = root.join("src");
        let dst = root.join("dst");
        let outside = root.join("outside");
        fs::create_dir_all(src.join("real")).unwrap();
        fs::write(src.join("real").join("a.txt"), b"alpha").unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"outside-secret").unwrap();
        let link = src.join("link-out");
        if !try_symlink_dir(&outside, &link) {
            return;
        }
        let loop_link = src.join("real").join("loop");
        let loop_made = try_symlink_dir(&src, &loop_link);
        copy_dir_atomic(&src, &dst).unwrap();
        assert_eq!(
            fs::read(dst.join("real").join("a.txt")).unwrap().as_slice(),
            b"alpha"
        );
        let copied_link = dst.join("link-out");
        let lmeta = fs::symlink_metadata(&copied_link).expect("symlink copied as entry");
        assert!(
            lmeta.file_type().is_symlink(),
            "symlink copied as real entry: {:?}",
            lmeta.file_type()
        );
        assert_eq!(
            fs::read(outside.join("secret.txt")).unwrap().as_slice(),
            b"outside-secret"
        );
        let outside_names: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(outside_names, vec!["secret.txt".to_string()]);
        if loop_made {
            assert!(fs::symlink_metadata(dst.join("real").join("loop"))
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }

    #[test]
    fn privilege_error_predicate_matches_raw_1314_only() {
        assert!(is_privilege_error(&std::io::Error::from_raw_os_error(1314)));
        assert!(!is_privilege_error(&std::io::Error::from_raw_os_error(5)));
        assert!(!is_privilege_error(&std::io::Error::from_raw_os_error(17)));
        assert!(!is_privilege_error(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn copy_symlink_skips_privilege_error_but_fails_other_errors() {
        let (root, _paths) = temp_paths("e5-symlink-priv");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("real.txt"), b"real").unwrap();
        let link = src.join("link");
        if !try_symlink_file(&src.join("real.txt"), &link) {
            return;
        }
        let skipped = root.join("skipped");
        let outcome = copy_symlink_with(&link, &skipped, |_t, _l, _d| {
            Err(std::io::Error::from_raw_os_error(1314))
        })
        .unwrap();
        assert_eq!(outcome, SymlinkOutcome::Skipped);
        assert!(!skipped.exists());

        let denied = root.join("denied");
        let err = copy_symlink_with(&link, &denied, |_t, _l, _d| {
            Err(std::io::Error::from_raw_os_error(5))
        })
        .expect_err("non-privilege symlink error must fail");
        assert!(format!("{:#}", err).contains("symlink"), "err: {:#}", err);
        assert!(!denied.exists());

        let copied = root.join("copied");
        let outcome =
            copy_symlink_with(&link, &copied, |_t, l, _d| fs::write(l, b"replacement")).unwrap();
        assert_eq!(outcome, SymlinkOutcome::Copied);
        assert_eq!(fs::read(&copied).unwrap().as_slice(), b"replacement");
    }

    #[test]
    fn move_dir_fast_path_and_cross_device_fallback() {
        let (root, _paths) = temp_paths("e9-move");
        let a = root.join("a");
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::write(a.join("sub").join("f.txt"), b"payload").unwrap();
        let b = root.join("b");
        move_dir_with(&a, &b, &mut |s: &Path, t: &Path| fs::rename(s, t)).unwrap();
        assert!(!a.exists());
        assert_eq!(
            fs::read(b.join("sub").join("f.txt")).unwrap().as_slice(),
            b"payload"
        );

        let c = root.join("c");
        let d = root.join("d");
        fs::create_dir_all(&c).unwrap();
        fs::write(c.join("f.txt"), b"cross").unwrap();
        let mut calls = 0;
        move_dir_with(&c, &d, &mut |s: &Path, t: &Path| {
            calls += 1;
            if calls == 1 {
                Err(exdev_error())
            } else {
                fs::rename(s, t)
            }
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert!(!c.exists());
        assert_eq!(fs::read(d.join("f.txt")).unwrap().as_slice(), b"cross");
        let leftovers: Vec<_> = fs::read_dir(&*root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {:?}", leftovers);
    }

    #[test]
    fn strict_move_reports_source_removal_failure_and_keeps_both_trees() {
        let (root, _paths) = temp_paths("e9-strict");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub").join("f.txt"), b"x").unwrap();
        let mut exdev = |_s: &Path, _d: &Path| Err::<(), _>(exdev_error());
        let mut strict_removals = 0;
        let res = {
            let mut fail_remove = |_p: &Path| -> std::io::Result<()> {
                strict_removals += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected source removal failure",
                ))
            };
            place_dir_with_remover(&src, &dst, true, &mut exdev, &mut fail_remove)
        };
        assert_eq!(strict_removals, 1);
        let err = res.expect_err("strict move must surface source removal failure");
        let msg = format!("{:#}", err);
        assert!(msg.contains("remove source"), "err: {}", msg);
        assert!(
            msg.contains("injected source removal failure"),
            "err: {}",
            msg
        );
        assert_eq!(
            fs::read(dst.join("sub").join("f.txt")).unwrap().as_slice(),
            b"x"
        );
        assert_eq!(
            fs::read(src.join("sub").join("f.txt")).unwrap().as_slice(),
            b"x"
        );

        let dst2 = root.join("dst2");
        let mut lenient_removals = 0;
        {
            let mut fail_remove = |_p: &Path| -> std::io::Result<()> {
                lenient_removals += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected source removal failure",
                ))
            };
            let mut exdev2 = |_s: &Path, _d: &Path| Err::<(), _>(exdev_error());
            place_dir_with_remover(&src, &dst2, false, &mut exdev2, &mut fail_remove).unwrap();
        }
        assert_eq!(lenient_removals, 1);
        assert_eq!(
            fs::read(dst2.join("sub").join("f.txt")).unwrap().as_slice(),
            b"x"
        );
        assert_eq!(
            fs::read(src.join("sub").join("f.txt")).unwrap().as_slice(),
            b"x"
        );
    }

    #[test]
    fn parse_staging_name_requires_exact_numeric_format() {
        assert_eq!(parse_staging_name("staging-12-345-678"), Some((12, 345)));
        assert_eq!(parse_staging_name("staging-1-2-3"), Some((1, 2)));
        assert_eq!(parse_staging_name("staging-1-2"), None);
        assert_eq!(parse_staging_name("staging-1-2-3-4"), None);
        assert_eq!(parse_staging_name("staging-a-2-3"), None);
        assert_eq!(parse_staging_name("staging-1-b-3"), None);
        assert_eq!(parse_staging_name("staging-1-2-c"), None);
        assert_eq!(parse_staging_name("staging--2-3"), None);
        assert_eq!(parse_staging_name("xstaging-1-2-3"), None);
        assert_eq!(parse_staging_name("staging-1-2-3.bak"), None);
    }

    #[test]
    fn prune_stale_staging_removes_only_stale_foreign_matching_dirs() {
        let (root, paths) = temp_paths("e13-prune");
        fs::create_dir_all(&paths.state_dir).unwrap();
        let now = now_unix();
        let old = now - 3 * 60 * 60;
        let stale = paths.state_dir.join(staging_name(999_999, old, 5));
        fs::create_dir_all(stale.join("unpacked")).unwrap();
        fs::write(stale.join("unpacked").join("x"), b"x").unwrap();
        let fresh = paths.state_dir.join(staging_name(999_998, now - 60, 5));
        fs::create_dir_all(&fresh).unwrap();
        let mine = paths
            .state_dir
            .join(staging_name(std::process::id(), old, 5));
        fs::create_dir_all(&mine).unwrap();
        let non_matching = paths.state_dir.join(format!("staging-abc-{}-1", old));
        fs::create_dir_all(&non_matching).unwrap();
        let short_name = paths.state_dir.join(format!("staging-1-{}", old));
        fs::create_dir_all(&short_name).unwrap();
        let regular = paths.state_dir.join(staging_name(999_997, old, 1));
        fs::write(&regular, b"file-not-dir").unwrap();
        let outside = root.join("outside-target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        let link = paths.state_dir.join(staging_name(999_996, old, 1));
        let link_made = try_symlink_dir(&outside, &link);

        let pruned = prune_stale_staging(&paths);
        assert_eq!(pruned, vec![stale.clone()]);
        assert!(!stale.exists(), "stale staging not removed");
        for kept in [&fresh, &mine, &non_matching, &short_name] {
            assert!(kept.exists(), "kept dir removed: {}", kept.display());
        }
        assert_eq!(fs::read(&regular).unwrap().as_slice(), b"file-not-dir");
        if link_made {
            assert!(fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                fs::read(outside.join("keep.txt")).unwrap().as_slice(),
                b"keep"
            );
        }
        let second = prune_stale_staging(&paths);
        assert!(
            second.is_empty(),
            "second prune should be a no-op: {:?}",
            second
        );
    }
}
