//! Supported simple file formats for built-in preview.
//!
//! Complex formats (Office documents, PDF, video, audio, archives, binaries,
//! RAW/PSD/HEIC/TIFF/SVG, etc.) are intentionally unsupported here so dedicated
//! future extensions can claim them cleanly.

use nianlai_ext_sdk::FileEntry;

/// Specificity returned for exact file extension matches.
pub const SPECIFICITY_EXACT_EXTENSION: u8 = 20;
/// Specificity returned for well-known extensionless text filenames (e.g. `Makefile`).
pub const SPECIFICITY_KNOWN_FILENAME: u8 = 15;

/// Markdown file extensions (lowercase, without leading dot).
pub const MARKDOWN_EXTENSIONS: &[&str] = &["md", "markdown", "mdx"];

/// Simple raster image file extensions (lowercase, without leading dot).
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico"];

/// Plain-text, configuration, and source-code extensions paired with their display language.
const TEXT_EXTENSION_SPECS: &[(&str, &str)] = &[
    ("txt", "Text"),
    ("log", "Log"),
    ("csv", "CSV"),
    ("tsv", "TSV"),
    ("ini", "Config"),
    ("cfg", "Config"),
    ("conf", "Config"),
    ("properties", "Config"),
    ("env", "Env"),
    ("gitignore", "Config"),
    ("gitattributes", "Config"),
    ("editorconfig", "Config"),
    ("rs", "Rust"),
    ("toml", "TOML"),
    ("json", "JSON"),
    ("jsonc", "JSON"),
    ("yaml", "YAML"),
    ("yml", "YAML"),
    ("xml", "XML"),
    ("html", "HTML"),
    ("htm", "HTML"),
    ("css", "CSS"),
    ("scss", "SCSS"),
    ("less", "SCSS"),
    ("js", "JavaScript"),
    ("mjs", "JavaScript"),
    ("cjs", "JavaScript"),
    ("jsx", "JSX"),
    ("ts", "TypeScript"),
    ("tsx", "TSX"),
    ("py", "Python"),
    ("pyi", "Python"),
    ("go", "Go"),
    ("java", "Java"),
    ("kt", "Kotlin"),
    ("kts", "Kotlin"),
    ("c", "C"),
    ("h", "C/C++ Header"),
    ("hpp", "C/C++ Header"),
    ("cpp", "C++"),
    ("cc", "C++"),
    ("cxx", "C++"),
    ("cs", "C#"),
    ("rb", "Ruby"),
    ("php", "PHP"),
    ("swift", "Swift"),
    ("sql", "SQL"),
    ("sh", "Shell"),
    ("bash", "Shell"),
    ("zsh", "Shell"),
    ("bat", "Batch"),
    ("cmd", "Batch"),
    ("ps1", "PowerShell"),
    ("psm1", "PowerShell"),
    ("lua", "Lua"),
    ("zig", "Zig"),
    ("vue", "Vue"),
    ("svelte", "Svelte"),
    ("gradle", "Gradle"),
    ("proto", "Protobuf"),
    ("graphql", "GraphQL"),
    ("diff", "Diff"),
    ("patch", "Diff"),
];

/// Plain-text, configuration, and source-code extensions (lowercase, without leading dot).
pub const TEXT_EXTENSIONS: &[&str] = &[
    "txt",
    "log",
    "csv",
    "tsv",
    "ini",
    "cfg",
    "conf",
    "properties",
    "env",
    "gitignore",
    "gitattributes",
    "editorconfig",
    "rs",
    "toml",
    "json",
    "jsonc",
    "yaml",
    "yml",
    "xml",
    "html",
    "htm",
    "css",
    "scss",
    "less",
    "js",
    "mjs",
    "cjs",
    "jsx",
    "ts",
    "tsx",
    "py",
    "pyi",
    "go",
    "java",
    "kt",
    "kts",
    "c",
    "h",
    "hpp",
    "cpp",
    "cc",
    "cxx",
    "cs",
    "rb",
    "php",
    "swift",
    "sql",
    "sh",
    "bash",
    "zsh",
    "bat",
    "cmd",
    "ps1",
    "psm1",
    "lua",
    "zig",
    "vue",
    "svelte",
    "gradle",
    "proto",
    "graphql",
    "diff",
    "patch",
];

/// Well-known extensionless text filenames (lowercase).
pub const EXTENSIONLESS_TEXT_NAMES: &[&str] = &[
    "makefile",
    "dockerfile",
    "readme",
    "license",
    "changelog",
    "notice",
    ".gitignore",
    ".gitattributes",
    ".env",
    ".editorconfig",
];

/// Normalized classification of a simple previewable file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimpleFormatKind {
    Markdown,
    Text { language: Option<&'static str> },
    Image,
}

fn normalized_ext(entry: &FileEntry) -> String {
    if !entry.extension.is_empty() {
        return entry
            .extension
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
    }
    std::path::Path::new(&entry.name)
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Returns owned lowercase extension names for a slice of static extension strings.
pub fn owned_extensions(exts: &[&str]) -> Vec<String> {
    exts.iter().map(|s| (*s).to_owned()).collect()
}

/// Classifies `entry` together with its provider specificity tier (`20` exact extension,
/// `15` known extensionless text filename).
pub fn classify_with_specificity(entry: &FileEntry) -> Option<(SimpleFormatKind, u8)> {
    if entry.is_dir {
        return None;
    }

    let ext = normalized_ext(entry);
    if !ext.is_empty() {
        if MARKDOWN_EXTENSIONS.contains(&ext.as_str()) {
            return Some((SimpleFormatKind::Markdown, SPECIFICITY_EXACT_EXTENSION));
        }
        if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            return Some((SimpleFormatKind::Image, SPECIFICITY_EXACT_EXTENSION));
        }
        if let Some((_, language)) = TEXT_EXTENSION_SPECS
            .iter()
            .find(|(candidate, _)| *candidate == ext.as_str())
        {
            return Some((
                SimpleFormatKind::Text {
                    language: Some(language),
                },
                SPECIFICITY_EXACT_EXTENSION,
            ));
        }
        return None;
    }

    let lower_name = entry.name.to_ascii_lowercase();
    let kind = match lower_name.as_str() {
        "makefile" => SimpleFormatKind::Text {
            language: Some("Makefile"),
        },
        "dockerfile" => SimpleFormatKind::Text {
            language: Some("Dockerfile"),
        },
        "readme" | "license" | "changelog" | "notice" => SimpleFormatKind::Text {
            language: Some("Text"),
        },
        ".gitignore" | ".gitattributes" | ".env" | ".editorconfig" => {
            SimpleFormatKind::Text {
                language: Some("Config"),
            }
        }
        _ => return None,
    };
    Some((kind, SPECIFICITY_KNOWN_FILENAME))
}

/// Classifies `entry` if it is a simple, commonly previewed file format.
pub fn classify_simple_format(entry: &FileEntry) -> Option<SimpleFormatKind> {
    classify_with_specificity(entry).map(|(kind, _)| kind)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn exported_extension_lists_match_specs_without_duplicates() {
        let spec_exts: Vec<&str> = TEXT_EXTENSION_SPECS.iter().map(|(e, _)| *e).collect();
        assert_eq!(TEXT_EXTENSIONS, spec_exts.as_slice());

        let mut seen = HashSet::new();
        for ext in MARKDOWN_EXTENSIONS
            .iter()
            .chain(IMAGE_EXTENSIONS.iter())
            .chain(TEXT_EXTENSIONS.iter())
        {
            assert_eq!(*ext, ext.to_ascii_lowercase());
            assert!(!ext.starts_with('.'));
            assert!(seen.insert(*ext), "duplicate extension: {ext}");
        }
    }
}
