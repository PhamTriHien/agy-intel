use std::path::Path;

use tree_sitter::Language;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LangId {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Java,
    C,
    Cpp,
    Go,
    Dart,
}

impl LangId {
    pub const ALL: &'static [LangId] = &[
        LangId::Rust,
        LangId::TypeScript,
        LangId::Tsx,
        LangId::JavaScript,
        LangId::Python,
        LangId::Java,
        LangId::C,
        LangId::Cpp,
        LangId::Go,
        LangId::Dart,
    ];

    pub fn from_extension(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "js" | "mjs" | "cjs" | "jsx" => Some(Self::JavaScript),
            "py" | "pyi" => Some(Self::Python),
            "java" => Some(Self::Java),
            "c" | "h" => Some(Self::C),
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Some(Self::Cpp),
            "go" => Some(Self::Go),
            "dart" => Some(Self::Dart),
            _ => None,
        }
    }

    pub fn detect_for_file(path: &Path, source: &str) -> Option<Self> {
        let base = Self::from_extension(path)?;
        if base == Self::C
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("h"))
            && (has_cpp_sibling(path) || looks_like_cpp_header(source))
        {
            return Some(Self::Cpp);
        }
        Some(base)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Some(Self::Rust),
            "typescript" | "ts" => Some(Self::TypeScript),
            "tsx" | "typescriptreact" => Some(Self::Tsx),
            "javascript" | "js" | "jsx" | "javascriptreact" => Some(Self::JavaScript),
            "python" | "py" => Some(Self::Python),
            "java" => Some(Self::Java),
            "c" => Some(Self::C),
            "cpp" | "c++" | "cxx" | "cc" => Some(Self::Cpp),
            "go" | "golang" => Some(Self::Go),
            "dart" | "flutter" => Some(Self::Dart),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Java => "java",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Go => "go",
            Self::Dart => "dart",
        }
    }

    pub fn lsp_language_id(&self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Tsx => "typescriptreact",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Java => "java",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Go => "go",
            Self::Dart => "dart",
        }
    }

    pub fn ts_language(&self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Java => tree_sitter_java::LANGUAGE.into(),
            Self::C => tree_sitter_c::LANGUAGE.into(),
            Self::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::Dart => tree_sitter_dart_orchard::LANGUAGE.into(),
        }
    }

    pub fn abi_version(&self) -> usize {
        self.ts_language().abi_version()
    }
}

fn has_cpp_sibling(path: &Path) -> bool {
    for ext in ["cpp", "cc", "cxx", "hpp"] {
        if path.with_extension(ext).is_file() {
            return true;
        }
    }
    false
}

fn looks_like_cpp_header(source: &str) -> bool {
    let mut in_block_comment = false;
    for raw_line in source.lines().take(400) {
        let mut line = raw_line.trim();
        if in_block_comment {
            if let Some(end_idx) = line.find("*/") {
                in_block_comment = false;
                line = line[end_idx + 2..].trim();
            } else {
                continue;
            }
        }
        if let Some(start_idx) = line.find("/*") {
            if let Some(end_rel) = line[start_idx + 2..].find("*/") {
                let before = &line[..start_idx];
                let after = &line[start_idx + 2 + end_rel + 2..];
                let combined = format!("{before} {after}");
                if line_has_cpp_marker(combined.trim()) {
                    return true;
                }
                continue;
            } else {
                in_block_comment = true;
                line = line[..start_idx].trim();
            }
        }
        if let Some(comment_idx) = line.find("//") {
            line = line[..comment_idx].trim();
        }
        if line.is_empty() {
            continue;
        }
        if line_has_cpp_marker(line) {
            return true;
        }
    }
    false
}

fn line_has_cpp_marker(line: &str) -> bool {
    const PREFIX_OR_SUBSTR: &[&str] = &[
        "namespace ",
        "using namespace ",
        "template<",
        "template <",
        "std::",
        "constexpr ",
        "nullptr",
        "typename ",
        "public:",
        "private:",
        "protected:",
        "virtual ",
        "#include <iostream>",
        "#include <vector>",
        "#include <string>",
        "#include <memory>",
        "#include <optional>",
        "#include <unordered_map>",
    ];
    if line.starts_with("class ") || line.contains(" class ") {
        return true;
    }
    PREFIX_OR_SUBSTR.iter().any(|m| line.contains(m))
}
