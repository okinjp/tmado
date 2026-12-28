use crate::core::FileMetadata;
use chrono::{DateTime, Utc};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    #[default]
    Other,
}

#[derive(Clone, Debug, Default)]
pub struct FileInfo {
    pub path: PathBuf,
    pub kind: FileKind,
    pub size: Option<u64>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub nlink: Option<u64>,
    pub inode: Option<u64>,
    pub blocks: Option<u64>,
    pub modified: Option<DateTime<Utc>>,
    pub accessed: Option<DateTime<Utc>>,
    pub changed: Option<DateTime<Utc>>,
    pub symlink_target: Option<PathBuf>,
    pub hash: Option<String>,
}

impl FileInfo {
    pub fn from_metadata(meta: &FileMetadata) -> Self {
        let kind = if meta.is_symlink {
            FileKind::Symlink
        } else if meta.is_dir {
            FileKind::Directory
        } else {
            FileKind::File
        };
        Self {
            path: meta.path.clone(),
            kind,
            size: if meta.is_dir { None } else { Some(meta.size) },
            modified: meta.modified,
            hash: meta.hash.clone(),
            ..Self::default()
        }
    }

    pub fn display_lines(&self, backend_label: &str) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(" General".to_string());
        lines.push(format!(
            "   Path        : {}",
            sanitize_display(&self.path.to_string_lossy())
        ));
        let mut type_label = match self.kind {
            FileKind::File => "Regular file",
            FileKind::Directory => "Directory",
            FileKind::Symlink => "Symbolic link",
            FileKind::Other => "Other",
        }
        .to_string();
        if let Some(extra) = file_extension_kind(&self.path) {
            type_label.push_str(&format!(" ({})", extra));
        }
        lines.push(format!("   Type        : {}", type_label));
        lines.push(format!(
            "   Backend     : {}",
            sanitize_display(backend_label)
        ));

        if let Some(size) = self.size {
            lines.push(String::new());
            lines.push(" Size".to_string());
            lines.push(format!("   Size        : {}", format_size(size)));
        }

        if self.mode.is_some()
            || self.uid.is_some()
            || self.gid.is_some()
            || self.owner.is_some()
            || self.group.is_some()
            || self.nlink.is_some()
        {
            lines.push(String::new());
            lines.push(" Permissions / Ownership".to_string());
            if let Some(mode) = self.mode {
                lines.push(format!("   Mode        : {}", format_mode(mode, self.kind)));
            }
            if let Some(owner) = self.uid.as_ref().map(|_| self.owner_line()) {
                lines.push(format!("   Owner       : {}", owner));
            } else if self.uid.is_some() || self.owner.is_some() {
                lines.push(format!("   Owner       : {}", self.owner_line()));
            }
            if self.gid.is_some() || self.group.is_some() {
                lines.push(format!("   Group       : {}", self.group_line()));
            }
            if let Some(nlink) = self.nlink {
                lines.push(format!("   Links       : {}", nlink));
            }
        }

        if self.inode.is_some() || self.blocks.is_some() {
            lines.push(String::new());
            lines.push(" Filesystem".to_string());
            if let Some(inode) = self.inode {
                lines.push(format!("   Inode       : {}", inode));
            }
            if let Some(blocks) = self.blocks {
                let bytes = blocks.saturating_mul(512);
                lines.push(format!(
                    "   Blocks      : {} ({})",
                    blocks,
                    format_size_short(bytes)
                ));
            }
        }

        if self.modified.is_some() || self.accessed.is_some() || self.changed.is_some() {
            lines.push(String::new());
            lines.push(" Timestamps".to_string());
            if let Some(modified) = self.modified {
                lines.push(format!("   Modified    : {}", format_timestamp(modified)));
            }
            if let Some(accessed) = self.accessed {
                lines.push(format!("   Accessed    : {}", format_timestamp(accessed)));
            }
            if let Some(changed) = self.changed {
                lines.push(format!("   Changed     : {}", format_timestamp(changed)));
            }
        }

        if let Some(target) = &self.symlink_target {
            lines.push(String::new());
            lines.push(" Symlink".to_string());
            lines.push(format!(
                "   Target      : {}",
                sanitize_display(&target.to_string_lossy())
            ));
        }

        lines.push(String::new());
        lines.push(" Hash".to_string());
        match &self.hash {
            Some(hash) => lines.push(format!("   Hash        : {}", sanitize_display(hash))),
            None => lines.push("   Hash        : (not computed)".to_string()),
        }
        lines
    }

    fn owner_line(&self) -> String {
        match (self.owner.as_deref(), self.uid) {
            (Some(name), Some(uid)) => format!("{} (uid {})", sanitize_display(name), uid),
            (Some(name), None) => sanitize_display(name),
            (None, Some(uid)) => format!("uid {}", uid),
            (None, None) => "-".to_string(),
        }
    }

    fn group_line(&self) -> String {
        match (self.group.as_deref(), self.gid) {
            (Some(name), Some(gid)) => format!("{} (gid {})", sanitize_display(name), gid),
            (Some(name), None) => sanitize_display(name),
            (None, Some(gid)) => format!("gid {}", gid),
            (None, None) => "-".to_string(),
        }
    }
}

fn file_extension_kind(path: &std::path::Path) -> Option<&'static str> {
    if crate::core::image_format::is_image_preview(path) {
        return Some("image");
    }
    if crate::core::archive::is_archive_preview(path) {
        return Some("archive");
    }
    None
}

pub fn sanitize_display(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

pub fn format_timestamp(dt: DateTime<Utc>) -> String {
    dt.with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S %:z")
        .to_string()
}

fn grouped_digits(value: u64) -> String {
    let raw = value.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (idx, ch) in raw.chars().enumerate() {
        if idx > 0 && (raw.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn format_size(size: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let exact = format!("{} bytes", grouped_digits(size));
    if size < 1024 {
        return exact;
    }
    let mut value = size as f64;
    let mut unit = "B";
    for candidate in UNITS {
        value /= 1024.0;
        unit = candidate;
        if value < 1024.0 || candidate == "EiB" {
            break;
        }
    }
    format!("{} ({:.2} {})", exact, value, unit)
}

pub fn format_size_short(size: u64) -> String {
    if size < 1024 {
        return format!("{} bytes", size);
    }
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = size as f64;
    let mut unit = "KiB";
    for candidate in UNITS {
        value /= 1024.0;
        unit = candidate;
        if value < 1024.0 || candidate == "EiB" {
            break;
        }
    }
    format!("{:.2} {}", value, unit)
}

pub fn format_mode(mode: u32, kind: FileKind) -> String {
    let file_type = mode & 0o170000;
    let type_char = match file_type {
        0o040000 => 'd',
        0o120000 => 'l',
        0o100000 => '-',
        0o020000 => 'c',
        0o060000 => 'b',
        0o010000 => 'p',
        0o140000 => 's',
        0 => match kind {
            FileKind::Directory => 'd',
            FileKind::Symlink => 'l',
            FileKind::File => '-',
            FileKind::Other => '?',
        },
        _ => '?',
    };
    let mut chars = [type_char, '-', '-', '-', '-', '-', '-', '-', '-', '-'];
    let bits = [
        (0o400, 1),
        (0o200, 2),
        (0o100, 3),
        (0o040, 4),
        (0o020, 5),
        (0o010, 6),
        (0o004, 7),
        (0o002, 8),
        (0o001, 9),
    ];
    for (bit, idx) in bits {
        if mode & bit != 0 {
            chars[idx] = match idx {
                1 | 4 | 7 => 'r',
                2 | 5 | 8 => 'w',
                _ => 'x',
            };
        }
    }
    if mode & 0o4000 != 0 {
        chars[3] = if mode & 0o100 != 0 { 's' } else { 'S' };
    }
    if mode & 0o2000 != 0 {
        chars[6] = if mode & 0o010 != 0 { 's' } else { 'S' };
    }
    if mode & 0o1000 != 0 {
        chars[9] = if mode & 0o001 != 0 { 't' } else { 'T' };
    }
    let symbolic: String = chars.iter().collect();
    format!("{} ({:04o})", symbolic, mode & 0o7777)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_info_size_and_mode_formatting() {
        assert_eq!(format_size(0), "0 bytes");
        assert_eq!(format_size(1023), "1,023 bytes");
        assert_eq!(format_size(1024), "1,024 bytes (1.00 KiB)");
        assert_eq!(format_size(1_234_567), "1,234,567 bytes (1.18 MiB)");
        assert!(format_size(1u64 << 50).ends_with("(1.00 PiB)"));
        assert!(format_size(1u64 << 60).ends_with("(1.00 EiB)"));
        assert_eq!(format_size_short(1u64 << 50), "1.00 PiB");
        assert_eq!(format_size_short(1u64 << 60), "1.00 EiB");
        assert_eq!(format_mode(0o100644, FileKind::File), "-rw-r--r-- (0644)");
        assert_eq!(
            format_mode(0o040755, FileKind::Directory),
            "drwxr-xr-x (0755)"
        );
        assert_eq!(
            format_mode(0o120777, FileKind::Symlink),
            "lrwxrwxrwx (0777)"
        );
        assert_eq!(format_mode(0o104755, FileKind::File), "-rwsr-xr-x (4755)");
        assert_eq!(
            format_mode(0o041777, FileKind::Directory),
            "drwxrwxrwt (1777)"
        );
        assert_eq!(format_mode(0o102755, FileKind::File), "-rwxr-sr-x (2755)");
    }

    #[test]
    fn test_file_info_display_lines_and_sanitization() {
        let mut info = FileInfo {
            path: PathBuf::from("/tmp/a\x1b[31m\nb.png"),
            kind: FileKind::File,
            size: Some(2048),
            mode: Some(0o100640),
            uid: Some(1000),
            gid: Some(100),
            owner: Some("alice".to_string()),
            group: None,
            nlink: Some(1),
            inode: Some(77),
            blocks: Some(4),
            modified: Some(DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap()),
            symlink_target: Some(PathBuf::from("/tmp/target\nname")),
            ..FileInfo::default()
        };
        let lines = info.display_lines("Local").join("\n");
        assert!(lines.contains("Regular file (image)"));
        assert!(lines.contains("2,048 bytes (2.00 KiB)"));
        assert!(lines.contains("-rw-r----- (0640)"));
        assert!(lines.contains("alice (uid 1000)"));
        assert!(lines.contains("gid 100"));
        assert!(lines.contains("Blocks      : 4 (2.00 KiB)"));
        assert!(lines.contains("Symlink"));
        assert!(lines.contains("/tmp/target\\nname"));
        assert!(!lines.contains('\x1b'));
        assert!(lines.contains("(not computed)"));
        // Missing POSIX fields are not shown for a backend that only returns size.
        info.mode = None;
        info.uid = None;
        info.gid = None;
        info.owner = None;
        info.group = None;
        info.nlink = None;
        info.inode = None;
        info.blocks = None;
        info.symlink_target = None;
        let lines = info.display_lines("OneDrive").join("\n");
        assert!(!lines.contains("Permissions / Ownership"));
        assert!(!lines.contains("Filesystem"));
        assert!(lines.contains("Backend     : OneDrive"));
    }

    #[test]
    fn test_file_extension_kind_uses_shared_archive_detection() {
        for path in ["a.zip", "a.tar.zst", "a.txz", "a.tar.bz2"] {
            let info = FileInfo {
                path: PathBuf::from(path),
                kind: FileKind::File,
                ..FileInfo::default()
            };
            assert!(
                info.display_lines("Local")
                    .join("\n")
                    .contains("Regular file (archive)"),
                "{path}"
            );
        }
    }
}
