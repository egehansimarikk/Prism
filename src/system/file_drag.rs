//! A drag of files over a window, however the window system reports it.

use std::path::PathBuf;
use std::sync::Arc;

/// A trace line, printed with `PRISM_DND_DEBUG=1`.
macro_rules! dnd_log {
    ($($arg:tt)*) => {
        if smithay_clipboard::dnd::debug() {
            eprintln!("prism-dnd: {}", format_args!($($arg)*));
        }
    };
}
pub(crate) use dnd_log;

/// Positions are the window system's logical pixels from the window's top left.
#[derive(Debug, Clone)]
pub enum FileDrag {
    Over { x: f64, y: f64, files: Arc<[PathBuf]> },
    Leave,
    Drop { x: f64, y: f64, files: Arc<[PathBuf]> },
}

/// The local files of a `text/uri-list`; comments and other schemes are skipped.
pub fn parse_uri_list(list: &str) -> Vec<PathBuf> {
    list.split(['\r', '\n', '\0'])
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| url::Url::parse(line.trim()).ok())
        .filter(|url| url.scheme() == "file")
        .filter_map(|url| url.to_file_path().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_lists_become_paths() {
        let list = "# from a file manager\r\nfile:///home/a/My%20Photo.png\r\nfile://localhost/tmp/%C3%A7.txt\r\n\
                    https://example.com/x.png\r\nsmb://server/share/y\r\n\r\n";
        assert_eq!(parse_uri_list(list), [PathBuf::from("/home/a/My Photo.png"), PathBuf::from("/tmp/ç.txt")]);
        let turkish = "file:///home/a/%C4%B0ndirilenler/%C3%A7a%C4%9Fr%C4%B1%20%C5%9Fiir%20%231.txt";
        assert_eq!(parse_uri_list(turkish), [PathBuf::from("/home/a/İndirilenler/çağrı şiir #1.txt")]);
        assert!(parse_uri_list("").is_empty());
    }
}
