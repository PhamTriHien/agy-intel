use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::ast::languages::LangId;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct CandidateSpec {
    bin_name: &'static str,
    lsp_args: &'static [&'static str],
    version_bin_override: Option<&'static str>,
    probe_args: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LspFamily {
    Rust,
    Dart,
    TypeScript,
    Python,
    Cpp,
    Go,
    Java,
}

impl LspFamily {
    pub const ALL: &'static [LspFamily] = &[
        LspFamily::Rust,
        LspFamily::Dart,
        LspFamily::TypeScript,
        LspFamily::Python,
        LspFamily::Cpp,
        LspFamily::Go,
        LspFamily::Java,
    ];

    pub fn from_lang(lang: LangId) -> Self {
        match lang {
            LangId::Rust => Self::Rust,
            LangId::Dart => Self::Dart,
            LangId::TypeScript | LangId::Tsx | LangId::JavaScript => Self::TypeScript,
            LangId::Python => Self::Python,
            LangId::C | LangId::Cpp => Self::Cpp,
            LangId::Go => Self::Go,
            LangId::Java => Self::Java,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Dart => "dart",
            Self::TypeScript => "typescript/javascript",
            Self::Python => "python",
            Self::Cpp => "c/cpp",
            Self::Go => "go",
            Self::Java => "java",
        }
    }

    pub fn env_override_key(&self) -> &'static str {
        match self {
            Self::Rust => "AGY_INTEL_LSP_RUST",
            Self::Dart => "AGY_INTEL_LSP_DART",
            Self::TypeScript => "AGY_INTEL_LSP_TS",
            Self::Python => "AGY_INTEL_LSP_PYTHON",
            Self::Cpp => "AGY_INTEL_LSP_CPP",
            Self::Go => "AGY_INTEL_LSP_GO",
            Self::Java => "AGY_INTEL_LSP_JAVA",
        }
    }

    pub fn install_hint(&self) -> &'static str {
        match self {
            Self::Rust => "rustup component add rust-analyzer",
            Self::Dart => "Install Flutter/Dart SDK and ensure dart is on PATH",
            Self::TypeScript => "npm i -g typescript-language-server typescript@6",
            Self::Python => "pip install basedpyright",
            Self::Cpp => "Install LLVM/clangd and add clangd to PATH",
            Self::Go => "go install golang.org/x/tools/gopls@latest",
            Self::Java => "Install Eclipse JDT.LS (jdtls) and add it to PATH",
        }
    }

    fn candidates(&self) -> &'static [CandidateSpec] {
        match self {
            Self::Rust => &[CandidateSpec {
                bin_name: "rust-analyzer",
                lsp_args: &[],
                version_bin_override: None,
                probe_args: &["--version"],
            }],
            Self::Dart => &[CandidateSpec {
                bin_name: "dart",
                lsp_args: &["language-server", "--protocol=lsp"],
                version_bin_override: None,
                probe_args: &["--version"],
            }],
            Self::TypeScript => &[
                CandidateSpec {
                    bin_name: "vtsls",
                    lsp_args: &["--stdio"],
                    version_bin_override: None,
                    probe_args: &["--version"],
                },
                CandidateSpec {
                    bin_name: "typescript-language-server",
                    lsp_args: &["--stdio"],
                    version_bin_override: None,
                    probe_args: &["--version"],
                },
            ],
            Self::Python => &[
                CandidateSpec {
                    bin_name: "basedpyright-langserver",
                    lsp_args: &["--stdio"],
                    version_bin_override: Some("basedpyright"),
                    probe_args: &["--version"],
                },
                CandidateSpec {
                    bin_name: "pyright-langserver",
                    lsp_args: &["--stdio"],
                    version_bin_override: Some("pyright"),
                    probe_args: &["--version"],
                },
                CandidateSpec {
                    bin_name: "pylsp",
                    lsp_args: &[],
                    version_bin_override: None,
                    probe_args: &["--version"],
                },
            ],
            Self::Cpp => &[CandidateSpec {
                bin_name: "clangd",
                lsp_args: &["--background-index=false"],
                version_bin_override: None,
                probe_args: &["--version"],
            }],
            Self::Go => &[CandidateSpec {
                bin_name: "gopls",
                lsp_args: &["serve"],
                version_bin_override: None,
                probe_args: &["version"],
            }],
            Self::Java => &[CandidateSpec {
                bin_name: "jdtls",
                lsp_args: &[],
                version_bin_override: None,
                probe_args: &["--help"],
            }],
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedLspCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub version_line: String,
}

#[derive(Debug, Clone)]
pub enum LspAvailability {
    Available(ResolvedLspCommand),
    Missing { reason: String, install_hint: &'static str },
}

static PROBE_CACHE: OnceLock<Mutex<HashMap<LspFamily, LspAvailability>>> = OnceLock::new();

pub async fn probe_lsp_family(family: LspFamily, force_refresh: bool) -> LspAvailability {
    let cache = PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if !force_refresh {
        if let Ok(guard) = cache.lock() {
            if let Some(cached) = guard.get(&family) {
                return cached.clone();
            }
        }
    }

    let probed = probe_lsp_uncached(family).await;
    if let Ok(mut guard) = cache.lock() {
        guard.insert(family, probed.clone());
    }
    probed
}

pub fn fast_detect_lsp_label(family: LspFamily) -> Option<&'static str> {
    if std::env::var(family.env_override_key())
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Some(match family {
            LspFamily::Rust => "rust (custom)",
            LspFamily::Dart => "dart (custom)",
            LspFamily::TypeScript => "ts/js (custom)",
            LspFamily::Python => "python (custom)",
            LspFamily::Cpp => "c/cpp (custom)",
            LspFamily::Go => "go (custom)",
            LspFamily::Java => "java (custom)",
        });
    }

    match family {
        LspFamily::Rust => {
            let found = which::which("rust-analyzer").ok()?;
            if rustup_has_installed_ra(&found) {
                Some("rust (rust-analyzer)")
            } else {
                None
            }
        }
        LspFamily::Dart => locate_candidate_binary(LspFamily::Dart, "dart")
            .map(|_| "dart (dart language-server)"),
        LspFamily::TypeScript => {
            if which::which("vtsls").is_ok() {
                Some("ts/js (vtsls)")
            } else if which::which("typescript-language-server").is_ok() {
                Some("ts/js (typescript-language-server)")
            } else {
                None
            }
        }
        LspFamily::Python => {
            if which::which("basedpyright-langserver").is_ok() {
                Some("python (basedpyright)")
            } else if which::which("pyright-langserver").is_ok() {
                Some("python (pyright)")
            } else if which::which("pylsp").is_ok() {
                Some("python (pylsp)")
            } else {
                None
            }
        }
        LspFamily::Cpp => which::which("clangd").ok().map(|_| "c/cpp (clangd)"),
        LspFamily::Go => which::which("gopls").ok().map(|_| "go (gopls)"),
        LspFamily::Java => which::which("jdtls").ok().map(|_| "java (jdtls)"),
    }
}

fn rustup_has_installed_ra(found_ra: &Path) -> bool {
    let path_low = found_ra.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    if !path_low.contains("/.cargo/bin/") {
        return true;
    }
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|h| PathBuf::from(h).join(".rustup"))
        });
    let Some(home) = rustup_home else {
        return true;
    };
    let toolchains_dir = home.join("toolchains");
    let Ok(entries) = std::fs::read_dir(&toolchains_dir) else {
        return true;
    };
    let bin_name = if cfg!(windows) {
        "rust-analyzer.exe"
    } else {
        "rust-analyzer"
    };
    for entry in entries.flatten() {
        if entry.path().join("bin").join(bin_name).is_file() {
            return true;
        }
    }
    false
}

async fn probe_lsp_uncached(family: LspFamily) -> LspAvailability {
    let env_key = family.env_override_key();
    if let Ok(raw_override) = std::env::var(env_key) {
        let trimmed = raw_override.trim();
        if !trimmed.is_empty() {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let bin = PathBuf::from(parts[0]);
            let extra_args: Vec<String> = parts[1..].iter().map(|s| (*s).to_string()).collect();
            match verify_executable(&bin, &[], &["--version"], parts[0]).await {
                Ok(ver) => {
                    let default_args: Vec<String> = if extra_args.is_empty() {
                        family
                            .candidates()
                            .first()
                            .map(|c| c.lsp_args.iter().map(|s| (*s).to_string()).collect())
                            .unwrap_or_default()
                    } else {
                        extra_args
                    };
                    return LspAvailability::Available(ResolvedLspCommand {
                        program: bin,
                        args: default_args,
                        version_line: ver,
                    });
                }
                Err(reason) => {
                    return LspAvailability::Missing {
                        reason: format!("{env_key}='{trimmed}' failed probe: {reason}"),
                        install_hint: family.install_hint(),
                    };
                }
            }
        }
    }

    let mut last_failure = None;
    for spec in family.candidates() {
        let Some((program, prefix_args)) = locate_candidate_binary(family, spec.bin_name) else {
            continue;
        };

        let probe_outcome = if let Some(ver_bin) = spec.version_bin_override {
            if let Some((ver_prog, ver_prefix)) = locate_version_companion(&program, ver_bin) {
                verify_executable(&ver_prog, &ver_prefix, spec.probe_args, ver_bin).await
            } else if program.is_file() {
                Ok(format!("{} (installed)", spec.bin_name))
            } else {
                Err("executable not found".to_string())
            }
        } else {
            verify_executable(&program, &prefix_args, spec.probe_args, spec.bin_name).await
        };

        match probe_outcome {
            Ok(version_line) => {
                let mut full_args = prefix_args;
                full_args.extend(spec.lsp_args.iter().map(|s| (*s).to_string()));
                return LspAvailability::Available(ResolvedLspCommand {
                    program,
                    args: full_args,
                    version_line,
                });
            }
            Err(err) => {
                last_failure = Some(format!("{} ({})", program.display(), err));
            }
        }
    }

    let names: Vec<&str> = family.candidates().iter().map(|c| c.bin_name).collect();
    let reason = match last_failure {
        Some(detail) => detail,
        None => format!("not found on PATH (checked: {})", names.join(", ")),
    };
    LspAvailability::Missing {
        reason,
        install_hint: family.install_hint(),
    }
}

fn locate_version_companion(main_program: &Path, companion_name: &str) -> Option<(PathBuf, Vec<String>)> {
    if let Some(dir) = main_program.parent() {
        for ext in ["exe", "cmd", ""] {
            let candidate = if ext.is_empty() {
                dir.join(companion_name)
            } else {
                dir.join(format!("{companion_name}.{ext}"))
            };
            if candidate.is_file() {
                if let Some(unwrapped) = resolve_windows_npm_cmd(&candidate) {
                    return Some(unwrapped);
                }
                return Some((candidate, Vec::new()));
            }
        }
    }
    let found = which::which(companion_name).ok()?;
    if let Some(unwrapped) = resolve_windows_npm_cmd(&found) {
        return Some(unwrapped);
    }
    Some((found, Vec::new()))
}

fn locate_candidate_binary(family: LspFamily, bin_name: &str) -> Option<(PathBuf, Vec<String>)> {
    if family == LspFamily::Dart {
        if let Ok(found) = which::which(bin_name) {
            if let Some(direct_exe) = resolve_windows_dart_exe(&found) {
                return Some((direct_exe, Vec::new()));
            }
            return Some((found, Vec::new()));
        }
        #[cfg(windows)]
        {
            let known = PathBuf::from(r"C:\src\flutter\bin\cache\dart-sdk\bin\dart.exe");
            if known.is_file() {
                return Some((known, Vec::new()));
            }
        }
        return None;
    }

    let found = which::which(bin_name).ok()?;
    if let Some(unwrapped) = resolve_windows_npm_cmd(&found) {
        return Some(unwrapped);
    }
    Some((found, Vec::new()))
}

fn resolve_windows_npm_cmd(found_path: &Path) -> Option<(PathBuf, Vec<String>)> {
    let ext = found_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext != "cmd" && ext != "bat" {
        return None;
    }
    let cmd_dir = found_path.parent()?;
    let content = std::fs::read_to_string(found_path).ok()?;

    let mut script_rel: Option<String> = None;
    for chunk in content.split('"') {
        let trimmed = chunk.trim();
        let rest = trimmed
            .strip_prefix("%dp0%\\")
            .or_else(|| trimmed.strip_prefix("%~dp0\\"))
            .or_else(|| trimmed.strip_prefix("%dp0%/"))
            .or_else(|| trimmed.strip_prefix("%~dp0/"));
        if let Some(rel) = rest {
            let low = rel.to_ascii_lowercase();
            if low.ends_with(".js") || low.ends_with(".mjs") || low.ends_with(".cjs") {
                script_rel = Some(rel.to_string());
                break;
            }
        }
    }

    let rel = script_rel?;
    let script_path = cmd_dir.join(rel);
    if !script_path.is_file() {
        return None;
    }

    let local_node = cmd_dir.join("node.exe");
    let node_exe = if local_node.is_file() {
        local_node
    } else {
        which::which("node").ok()?
    };

    Some((node_exe, vec![script_path.to_string_lossy().into_owned()]))
}

fn resolve_windows_dart_exe(found_path: &Path) -> Option<PathBuf> {
    let ext = found_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "bat" || ext == "cmd" {
        if let Some(bin_dir) = found_path.parent() {
            let sdk_exe = bin_dir
                .join("cache")
                .join("dart-sdk")
                .join("bin")
                .join("dart.exe");
            if sdk_exe.is_file() {
                return Some(sdk_exe);
            }
            let sibling_exe = bin_dir.join("dart.exe");
            if sibling_exe.is_file() {
                return Some(sibling_exe);
            }
        }
    }
    None
}

async fn verify_executable(
    program: &Path,
    prefix_args: &[String],
    probe_args: &[&str],
    display_label: &str,
) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(prefix_args)
        .args(probe_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn failed: {e}"))?;

    let output = tokio::time::timeout(Duration::from_secs(6), child.wait_with_output())
        .await
        .map_err(|_| "version probe timed out after 6s".to_string())?
        .map_err(|e| format!("wait failed: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}\n{}", stdout.trim(), stderr.trim());

    if combined.contains("Unknown binary") && combined.contains("official toolchain") {
        return Err("rustup proxy shim present without installed component".to_string());
    }

    let label_low = display_label.to_ascii_lowercase();
    let strict_zero = label_low.contains("rust-analyzer")
        || label_low.starts_with("dart")
        || label_low.contains("clangd")
        || label_low.contains("gopls")
        || label_low.contains("typescript-language-server")
        || label_low.contains("vtsls")
        || label_low.contains("basedpyright")
        || label_low.contains("pyright");

    if strict_zero && !output.status.success() {
        let first_err = combined
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("non-zero exit");
        return Err(first_err.trim().to_string());
    }

    let raw_summary: String = combined
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("available")
        .chars()
        .take(100)
        .collect();

    if raw_summary
        .chars()
        .all(|c| c.is_ascii_digit() || c == '.' || c == '-')
        && !raw_summary.is_empty()
    {
        Ok(format!("{display_label} {raw_summary}"))
    } else {
        Ok(raw_summary)
    }
}
