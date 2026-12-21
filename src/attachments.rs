//! Pictures that go with a message.
//!
//! A message names a picture with `@`: `@shot.png`, `@"my shot.png"`,
//! `@~/Pictures/a.jpg`. A terminal pastes the path of a file dragged onto
//! it, so a paste that is nothing but the paths of pictures is turned into
//! such mentions ([`dropped`]), and dragging a picture in attaches it.
//!
//! Only what the user wrote is read for mentions: their own prompt, never a
//! model's words, a template or a file. A mention is a picture when the file
//! is there and its first bytes are a PNG, JPEG, GIF or WebP, whatever its
//! name. Anything else beginning with `@` is left as the text it is.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use base64::Engine;

use crate::llm;

/// The largest picture attached, in bytes of the file. The providers that
/// take pictures refuse larger ones.
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;
/// The most pictures one message carries.
pub const MAX_IMAGES: usize = 10;

/// One picture found for a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attached {
    pub image: llm::ImageContent,
    /// The file, as the message named it.
    pub named: String,
    pub bytes: u64,
}

impl Attached {
    /// The picture in a few words: `shot.png (PNG, 34 kB)`.
    pub fn describe(&self) -> String {
        let name = Path::new(&self.named).file_name().map_or_else(
            || self.named.clone(),
            |name| name.to_string_lossy().into_owned(),
        );
        format!(
            "{name} ({}, {})",
            kind_name(&self.image.mime_type),
            size_words(self.bytes)
        )
    }
}

/// What a message's mentions came to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub images: Vec<Attached>,
    /// Pictures that were named and cannot go: too large, too many,
    /// unreadable. Each says which and why.
    pub problems: Vec<String>,
}

/// `PNG` for `image/png`, and so on.
pub fn kind_name(mime_type: &str) -> &'static str {
    match mime_type {
        "image/png" => "PNG",
        "image/jpeg" => "JPEG",
        "image/gif" => "GIF",
        "image/webp" => "WebP",
        _ => "image",
    }
}

/// A size as people say it.
pub fn size_words(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} kB", bytes.div_ceil(1024))
    } else {
        format!("{bytes} bytes")
    }
}

/// The kind of picture these first bytes begin, if they begin one that
/// models take.
pub fn sniff(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Where a mention points: `~` is the home directory, a `file://` address
/// is its path, and anything not absolute is under `cwd`.
fn resolve(named: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let named = named
        .strip_prefix("file://")
        .map_or_else(|| named.to_owned(), percent_decoded);
    // `file:///C:/Users/…` names `C:/Users/…`.
    let named = match named.as_bytes() {
        [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => named[1..].to_owned(),
        _ => named,
    };
    if let Some(home) = home {
        if named == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = named
            .strip_prefix("~/")
            .or_else(|| named.strip_prefix("~\\"))
        {
            return home.join(rest);
        }
    }
    let path = PathBuf::from(&named);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
        match (bytes[index], hex(index + 1), hex(index + 2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push((high * 16 + low) as u8);
                index += 3;
            }
            (byte, _, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// The kind of picture the file is, when it is one: a regular file whose
/// first bytes say so.
fn picture_kind(path: &Path) -> Option<(&'static str, u64)> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut head = [0_u8; 16];
    let mut file = fs::File::open(path).ok()?;
    let read = file.read(&mut head).ok()?;
    Some((sniff(&head[..read])?, metadata.len()))
}

/// One word of a prompt or a paste: a path, quoted or not.
struct Word {
    /// What it names, quotes and escapes taken off.
    named: String,
    /// Whether it was written with a leading `@`.
    mention: bool,
    quoted: bool,
}

/// Splits text into words as a shell would for paths: quotes hold spaces,
/// and so does a backslash before one.
fn words(text: &str) -> Vec<Word> {
    let mut found = Vec::new();
    let mut characters = text.char_indices().peekable();
    while let Some(&(_, first)) = characters.peek() {
        if first.is_whitespace() {
            characters.next();
            continue;
        }
        let mut mention = false;
        if first == '@' {
            mention = true;
            characters.next();
        }
        let mut named = String::new();
        let mut quoted = false;
        if let Some(&(_, quote)) = characters.peek()
            && (quote == '"' || quote == '\'')
        {
            characters.next();
            let rest = characters.clone();
            for (_, character) in characters.by_ref() {
                if character == quote {
                    quoted = true;
                    break;
                }
                named.push(character);
            }
            if !quoted {
                // An apostrophe or a stray quote, not a quoted path: what
                // follows it is read as words of its own.
                characters = rest;
                named = quote.to_string();
            }
        }
        if !quoted {
            while let Some(&(_, character)) = characters.peek() {
                if character.is_whitespace() {
                    break;
                }
                characters.next();
                // A space a terminal escaped when it pasted the path.
                if character == '\\'
                    && let Some(&(_, ' ')) = characters.peek()
                {
                    characters.next();
                    named.push(' ');
                    continue;
                }
                named.push(character);
            }
        }
        found.push(Word {
            named,
            mention,
            quoted,
        });
    }
    found
}

/// The picture a word names, trying it as written and then without the
/// punctuation a sentence puts after it.
fn picture_named(
    word: &Word,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<(String, PathBuf, &'static str, u64)> {
    let mut candidates = vec![word.named.clone()];
    if !word.quoted {
        let trimmed = word
            .named
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']']);
        if trimmed.len() < word.named.len() && !trimmed.is_empty() {
            candidates.push(trimmed.to_owned());
        }
    }
    candidates.into_iter().find_map(|named| {
        let path = resolve(&named, cwd, home);
        let (kind, bytes) = picture_kind(&path)?;
        Some((named, path, kind, bytes))
    })
}

/// The pictures a message names with `@`. Mentions of anything else are
/// nobody's business here and stay as text.
pub fn mentioned(text: &str, cwd: &Path, home: Option<&Path>) -> Found {
    let mut found = Found::default();
    let mut seen = Vec::new();
    for word in words(text) {
        if !word.mention {
            continue;
        }
        let Some((named, path, kind, bytes)) = picture_named(&word, cwd, home) else {
            continue;
        };
        // Named twice, a picture is still one picture.
        if seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());
        if bytes > MAX_BYTES {
            found.problems.push(format!(
                "{named} is {}; a picture over {} cannot be attached.",
                size_words(bytes),
                size_words(MAX_BYTES)
            ));
            continue;
        }
        if found.images.len() >= MAX_IMAGES {
            found.problems.push(format!(
                "{named} is one picture too many: a message carries at most {MAX_IMAGES}."
            ));
            continue;
        }
        match fs::read(&path) {
            Ok(data) => found.images.push(Attached {
                image: llm::ImageContent {
                    data: base64::engine::general_purpose::STANDARD.encode(&data),
                    mime_type: kind.to_owned(),
                },
                named,
                bytes,
            }),
            Err(error) => found
                .problems
                .push(format!("{named} could not be read: {error}.")),
        }
    }
    found
}

/// What a paste becomes when it is nothing but the paths of pictures, which
/// is how a terminal pastes files dragged onto it: the same paths as `@`
/// mentions, with a space after. `None` for every other paste, which is
/// left exactly as it came.
pub fn dropped(paste: &str, cwd: &Path, home: Option<&Path>) -> Option<String> {
    let all = words(paste.trim());
    if all.is_empty() || all.len() > MAX_IMAGES {
        return None;
    }
    let mut mentions = Vec::new();
    for word in &all {
        // Exactly the file, with nothing of a sentence around it.
        let path = resolve(&word.named, cwd, home);
        picture_kind(&path)?;
        mentions.push(mention(&word.named));
    }
    Some(format!("{} ", mentions.join(" ")))
}

/// A path as a mention: quoted when it has a space in it.
pub fn mention(named: &str) -> String {
    if named.chars().any(char::is_whitespace) {
        let quote = if named.contains('"') { '\'' } else { '"' };
        format!("@{quote}{named}{quote}")
    } else {
        format!("@{named}")
    }
}

/// The message a prompt and its pictures make. With no pictures it is the
/// plain text message it always was.
pub fn user_message(
    text: impl Into<String>,
    images: Vec<llm::ImageContent>,
    at: i64,
) -> llm::Message {
    let text = text.into();
    if images.is_empty() {
        return llm::Message::User(llm::UserMessage::text(text, at));
    }
    let mut blocks = Vec::with_capacity(images.len() + 1);
    if !text.is_empty() {
        blocks.push(llm::ContentBlock::text(text));
    }
    blocks.extend(images.into_iter().map(llm::ContentBlock::Image));
    llm::Message::User(llm::UserMessage {
        content: llm::UserContent::Blocks(blocks),
        timestamp: at,
        ..llm::UserMessage::text("", at)
    })
}

/// The pictures in a user message.
pub fn images_of(content: &llm::UserContent) -> Vec<llm::ImageContent> {
    images_in(content).into_iter().cloned().collect()
}

/// [`images_of`] without copying them: a picture is megabytes, and a
/// conversation is looked through often.
pub fn images_in(content: &llm::UserContent) -> Vec<&llm::ImageContent> {
    match content {
        llm::UserContent::Text(_) => Vec::new(),
        llm::UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                llm::ContentBlock::Image(image) => Some(image),
                _ => None,
            })
            .collect(),
    }
}

/// How many bytes a picture is, from its base64.
pub fn decoded_len(image: &llm::ImageContent) -> u64 {
    let padding = image
        .data
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'=')
        .count();
    (image.data.len() as u64 / 4 * 3).saturating_sub(padding as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0\0\x10JFIF";

    fn workspace(label: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-attachments-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&directory).expect("workspace");
        directory
    }

    #[test]
    fn a_stray_quote_does_not_hide_a_later_picture() {
        let found = words("'Twas fine before, see @shot.png");
        assert!(
            found
                .iter()
                .any(|word| word.mention && word.named == "shot.png")
        );
        assert_eq!(found[0].named, "'Twas");
    }

    #[test]
    fn a_picture_is_known_by_its_bytes_not_its_name() {
        assert_eq!(sniff(PNG), Some("image/png"));
        assert_eq!(sniff(JPEG), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF89a\x01\0"), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\x24\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"RIFF\x24\0\0\0WAVEfmt "), None);
        assert_eq!(sniff(b"<svg xmlns"), None);
        assert_eq!(sniff(b""), None);
    }

    #[test]
    fn a_message_names_its_pictures_with_an_at_sign() {
        let cwd = workspace("mentions");
        let home = workspace("home");
        fs::write(cwd.join("shot.png"), PNG).expect("file");
        fs::write(cwd.join("my shot.png"), JPEG).expect("file");
        fs::write(cwd.join("notes.png"), b"not a picture at all").expect("file");
        fs::create_dir_all(home.join("Pictures")).expect("directory");
        fs::write(home.join("Pictures").join("cat.jpg"), JPEG).expect("file");

        let found = mentioned(
            "why is @shot.png, like @\"my shot.png\" and @~/Pictures/cat.jpg? ask @alice or see @notes.png and @missing.png. shot.png again @shot.png",
            &cwd,
            Some(&home),
        );
        assert!(found.problems.is_empty(), "{:?}", found.problems);
        assert_eq!(
            found
                .images
                .iter()
                .map(|attached| (attached.named.as_str(), attached.image.mime_type.as_str()))
                .collect::<Vec<_>>(),
            [
                ("shot.png", "image/png"),
                ("my shot.png", "image/jpeg"),
                ("~/Pictures/cat.jpg", "image/jpeg"),
            ]
        );
        let first = &found.images[0];
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&first.image.data)
                .expect("base64"),
            PNG
        );
        assert_eq!(
            first.describe(),
            format!("shot.png (PNG, {} bytes)", PNG.len())
        );
        assert_eq!(decoded_len(&first.image), PNG.len() as u64);

        // Without the sign a path is words, whatever it points at.
        assert!(
            mentioned("look at shot.png", &cwd, Some(&home))
                .images
                .is_empty()
        );
        // An address of a file, as some terminals paste one.
        let address = format!("@file://{}", cwd.join("my%20shot.png").display());
        assert_eq!(mentioned(&address, &cwd, None).images.len(), 1);
        let _ = fs::remove_dir_all(cwd);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn a_picture_too_large_or_one_too_many_is_said_and_not_sent() {
        let cwd = workspace("limits");
        let mut large = PNG.to_vec();
        large.resize(MAX_BYTES as usize + 1, 0);
        fs::write(cwd.join("huge.png"), &large).expect("file");
        let found = mentioned("@huge.png", &cwd, None);
        assert!(found.images.is_empty());
        assert_eq!(found.problems.len(), 1);
        assert!(
            found.problems[0].starts_with("huge.png is 5.0 MB"),
            "{:?}",
            found.problems
        );

        let mut text = String::new();
        for index in 0..=MAX_IMAGES {
            fs::write(cwd.join(format!("{index}.png")), PNG).expect("file");
            text.push_str(&format!("@{index}.png "));
        }
        let found = mentioned(&text, &cwd, None);
        assert_eq!(found.images.len(), MAX_IMAGES);
        assert_eq!(found.problems.len(), 1);
        assert!(
            found.problems[0].contains("one picture too many"),
            "{:?}",
            found.problems
        );
        let _ = fs::remove_dir_all(cwd);
    }

    #[test]
    fn files_dragged_onto_the_terminal_become_mentions_and_other_pastes_stay() {
        let cwd = workspace("dropped");
        fs::write(cwd.join("shot.png"), PNG).expect("file");
        fs::write(cwd.join("my shot.png"), JPEG).expect("file");
        fs::write(cwd.join("notes.txt"), b"words").expect("file");
        let absolute = cwd.join("my shot.png");
        let absolute = absolute.to_string_lossy();

        // One file, as it is pasted bare, quoted, or with its space escaped.
        assert_eq!(
            dropped("shot.png\n", &cwd, None).as_deref(),
            Some("@shot.png ")
        );
        let quoted = format!("@\"{absolute}\" ");
        assert_eq!(
            dropped(&format!("'{absolute}'"), &cwd, None),
            Some(quoted.clone())
        );
        assert_eq!(
            dropped(&format!("\"{absolute}\""), &cwd, None),
            Some(quoted.clone())
        );
        if !cfg!(windows) {
            let escaped = absolute.replace(' ', "\\ ");
            assert_eq!(dropped(&escaped, &cwd, None), Some(quoted));
        }
        // Several at once.
        assert_eq!(
            dropped("shot.png 'my shot.png'", &cwd, None).as_deref(),
            Some("@shot.png @\"my shot.png\" ")
        );
        // Anything that is not only pictures is an ordinary paste.
        for paste in [
            "",
            "look at shot.png",
            "shot.png notes.txt",
            "notes.txt",
            "missing.png",
            "shot.png, please",
        ] {
            assert_eq!(dropped(paste, &cwd, None), None, "{paste:?}");
        }
        let _ = fs::remove_dir_all(cwd);
    }

    #[test]
    fn a_message_with_pictures_is_its_words_and_then_the_pictures() {
        let image = llm::ImageContent {
            data: "AAAA".to_owned(),
            mime_type: "image/png".to_owned(),
        };
        let plain = user_message("hello", Vec::new(), 7);
        assert!(matches!(
            &plain,
            llm::Message::User(user) if user.content.text() == Some("hello") && user.timestamp == 7
        ));
        let llm::Message::User(with) = user_message("what is this?", vec![image.clone()], 7) else {
            unreachable!()
        };
        assert_eq!(
            with.content.blocks(),
            vec![
                llm::ContentBlock::text("what is this?"),
                llm::ContentBlock::Image(image.clone())
            ]
        );
        assert_eq!(images_of(&with.content), vec![image.clone()]);
        // A picture with nothing said is a picture alone.
        let llm::Message::User(alone) = user_message("", vec![image.clone()], 7) else {
            unreachable!()
        };
        assert_eq!(
            alone.content.blocks(),
            vec![llm::ContentBlock::Image(image)]
        );
    }
}
