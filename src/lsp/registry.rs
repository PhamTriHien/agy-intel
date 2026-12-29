use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::ast::languages::LangId;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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
            Self::TypeScript => "npm i -g typescript-language-server typescript",
            Self::Python => "pip install basedpyright",
            Self::Cpp => "Install LLVM/clangd and add clangd to PATH",
            Self::Go => "go install golang.org/x/tools/gopls@latest",
            Self::Java => "Install Eclipse JDT.LS (jdtls) and add it to PATH",
        }
    }

    fn candidates(&self) -> &'static [(&'static str, &'static [&'static str], &'static [&'static str])] {
        // (binary_name, lsp_stdio_args, probe_version_args)
        match self {
            Self::Rust => &[("rust-analyzer", &[], &["--version"])],
            Self::Dart => &[("dart", &["language-server", "--protocol=lsp"], &["--version"])],
            Self::TypeScript => &[
                ("vtsls", &["--stdio"], &["--version"]),
                ("typescript-language-server", &["--stdio"], &["--version"]),
            ],
            Self::Python => &[
                ("basedpyright-langserver", &["--stdio"], &["--version"]),
                ("pyright-langserver", &["--stdio"], &["--version"]),
                ("pylsp", &[], &["--version"]),
            ],
            Self::Cpp => &[("clangd", &["--background-index=false"], &["--version"])],
            Self::Go => &[("gopls", &["serve"], &["version"])],
            Self::Java => &[("jdtls", &[], &["--help"])],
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

async fn probe_lsp_uncached(family: LspFamily) -> LspAvailability {
    let env_key = family.env_override_key();
    if let Ok(raw_override) = std::env::var(env_key) {
        let trimmed = raw_override.trim();
        if !trimmed.is_empty() {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let bin = PathBuf::from(parts[0]);
            let extra_args: Vec<String> = parts[1..].iter().map(|s| (*s).to_string()).collect();
            match verify_executable(&bin, &["--version"]).await {
                Ok(ver) => {
                    let default_args: Vec<String> = if extra_args.is_empty() {
                        family
                            .candidates()
                            .first()
                            .map(|(_, a, _)| a.iter().map(|s| (*s).to_string()).collect())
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
    for (bin_name, lsp_args, probe_args) in family.candidates() {
        let Some(candidate_path) = locate_candidate_binary(family, bin_name) else {
            continue;
        };
        match verify_executable(&candidate_path, probe_args).await {
            Ok(version_line) => {
                return LspAvailability::Available(ResolvedLspCommand {
                    program: candidate_path,
                    args: lsp_args.iter().map(|s| (*s).to_string()).collect(),
                    version_line,
                });
            }
            Err(err) => {
                last_failure = Some(format!("{} ({})", candidate_path.display(), err));
            }
        }
    }

    let names: Vec<&str> = family.candidates().iter().map(|(n, _, _)| *n).collect();
    let reason = match last_failure {
        Some(detail) => detail,
        None => format!("not found on PATH (checked: {})", names.join(", ")),
    };
    LspAvailability::Missing {
        reason,
        install_hint: family.install_hint(),
    }
}

fn locate_candidate_binary(family: LspFamily, bin_name: &str) -> Option<PathBuf> {
    if family == LspFamily::Dart {
        if let Ok(found) = which::which(bin_name) {
            if let Some(direct_exe) = resolve_windows_dart_exe(&found) {
                return Some(direct_exe);
            }
            return Some(found);
        }
        #[cfg(windows)]
        {
            let known = PathBuf::from(r"C:\src\flutter\bin\cache\dart-sdk\bin\dart.exe");
            if known.is_file() {
                return Some(known);
            }
        }
        return None;
    }
    which::which(bin_name).ok()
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

async fn verify_executable(program: &Path, probe_args: &[&str]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(probe_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn failed: {e}"))?;

    let output = tokio::time::timeout(Duration::from_secs(3), child.wait_with_output())
        .await
        .map_err(|_| "version probe timed out after 3s".to_string())?
        .map_err(|e| format!("wait failed: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}\n{}", stdout.trim(), stderr.trim());

    if combined.contains("Unknown binary") && combined.contains("official toolchain") {
        return Err("rustup proxy shim present without installed component".to_string());
    }

    let name_low = program
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let strict_zero = name_low.contains("rust-analyzer")
        || name_low.starts_with("dart")
        || name_low.contains("clangd")
        || name_low.contains("gopls");

    if strict_zero && !output.status.success() {
        let first_err = combined
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("non-zero exit");
        return Err(first_err.trim().to_string());
    }

    let summary = combined
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("available")
        .chars()
        .take(100)
        .collect();
    Ok(summary)
}
