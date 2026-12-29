use crate::paths::AppPaths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoteColor {
    None,
    Sky,
    Lilac,
    Sage,
    Sand,
    Rose,
}
impl NoteColor {
    pub const ALL: [Self; 6] = [
        Self::None,
        Self::Sky,
        Self::Lilac,
        Self::Sage,
        Self::Sand,
        Self::Rose,
    ];
}

pub fn hashtag_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    static HASHTAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|\s)(#[\p{L}\p{N}_-]+)").expect("valid hashtag regex")
    });
    HASHTAG
        .captures_iter(text)
        .map(|capture| capture.get(1).expect("hashtag capture").range())
        .collect()
}

pub fn labels(text: &str) -> Vec<String> {
    let mut labels: Vec<_> = hashtag_ranges(text)
        .into_iter()
        .map(|range| text[range.start + 1..range.end].to_lowercase())
        .collect();
    labels.sort();
    labels.dedup();
    labels
}

pub fn checklist_item(line: &str) -> Option<(bool, &str)> {
    let prefix = line.get(..6)?;
    if prefix == "- [ ] " {
        Some((false, &line[6..]))
    } else if prefix.eq_ignore_ascii_case("- [x] ") {
        Some((true, &line[6..]))
    } else {
        None
    }
}

pub fn toggle_checklist(text: &str, index: usize) -> String {
    text.split('\n')
        .enumerate()
        .map(|(i, line)| {
            if i == index
                && let Some((checked, item)) = checklist_item(line)
            {
                format!("- [{}] {item}", if checked { " " } else { "x" })
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    pub id: String,
    pub text: String,
    pub pinned: bool,
    pub archived: bool,
    pub color: NoteColor,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Put(Note),
    Delete(String),
}
impl Op {
    fn id(&self) -> &str {
        match self {
            Self::Put(note) => &note.id,
            Self::Delete(id) => id,
        }
    }
    fn apply(&self, notes: &mut Vec<Note>) {
        notes.retain(|note| note.id != self.id());
        if let Self::Put(note) = self {
            notes.push(note.clone());
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Store {
    pub notes: Vec<Note>,
}
impl Store {
    /// Damaged notes are set aside with a notice, so the app still starts.
    pub fn load(paths: &AppPaths) -> Result<(Self, Option<String>)> {
        let path = paths.data_dir.join("notes.json");
        if !path.exists() {
            return Ok((Self::default(), None));
        }
        match serde_json::from_slice(&std::fs::read(&path)?) {
            Ok(store) => Ok((store, None)),
            Err(error) => {
                std::fs::rename(&path, path.with_extension("json.bad"))
                    .context("cannot preserve damaged notes")?;
                eprintln!("typeaside: cannot read notes: {error}");
                let notice = "Couldn't read your notes. They were kept as notes.json.bad.";
                Ok((Self::default(), Some(notice.into())))
            }
        }
    }
    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        std::fs::create_dir_all(&paths.data_dir)?;
        let path = paths.data_dir.join("notes.json");
        let temp = paths.data_dir.join("notes.json.tmp");
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        std::fs::rename(temp, path)?;
        Ok(())
    }
    pub fn change(&mut self, op: Op) {
        op.apply(&mut self.notes);
        self.sort();
    }
    fn sort(&mut self) {
        self.notes
            .sort_by_key(|note| std::cmp::Reverse(note.created_at));
    }
}

pub fn new_note(text: String) -> Result<Note> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("Could not generate note ID"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let id = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    let now = chrono::Utc::now().timestamp_millis();
    Ok(Note {
        id,
        text,
        pinned: false,
        archived: false,
        color: NoteColor::None,
        created_at: now,
        updated_at: now,
    })
}
