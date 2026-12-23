use rmcp::model::ContentBlock;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use substructure_files::Error as Files;
use substructure_volumes::{Change, Changed, Edit as Replaced, Error, MAIN, Of};

use crate::read::{VOLUME, named, text};
use crate::tool::{Asked, Failed};
use crate::{Host, Opened};

const REF: &str = "The snapshot or branch to edit: the ref the last edit gave, to build on it. \
    What it names stays as it is, and the result gives a new ref.";

#[derive(Deserialize, JsonSchema)]
pub struct Write {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    #[schemars(description = REF)]
    pub r#ref: String,
    pub files: Vec<Written>,
}

#[derive(Deserialize, JsonSchema)]
pub struct Written {
    /// The file's path. Its folders are made.
    pub path: String,
    /// The file's whole text.
    pub text: String,
}

impl<H: Host> Asked<H> for Write {
    const NAME: &str = "file_write";
    const ABOUT: &str = "Write text files, in place of any at their paths. All of them make one \
        snapshot, whose ref the result gives.";
    const READS: bool = false;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.r#ref])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let changes = self.files.into_iter().map(|file| Change::Write {
            path: file.path,
            bytes: file.text.into_bytes(),
            mime: None,
        });
        change(on, &self.volume, &self.r#ref, changes.collect()).await
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct Edit {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    #[schemars(description = REF)]
    pub r#ref: String,
    /// The replacements, made in order, in any number of files. Give them all in one call: two
    /// calls on one ref make two snapshots, neither with both.
    pub edits: Vec<Replace>,
}

#[derive(Deserialize, JsonSchema)]
pub struct Replace {
    /// The file's path.
    pub path: String,
    /// The text to replace, exactly as it is in the file. It must be there once, unless
    /// replace_all is set.
    pub old_text: String,
    /// The text to put in its place.
    pub new_text: String,
    /// Replace every match.
    #[serde(default)]
    pub replace_all: bool,
}

impl<H: Host> Asked<H> for Edit {
    const NAME: &str = "file_edit";
    const ABOUT: &str = "Replace text in one or more text files. All the edits make one \
        snapshot, whose ref the result gives, or none if one fails.";
    const READS: bool = false;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.r#ref])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let changes = self.edits.into_iter().map(|edit| Change::Edit {
            path: edit.path,
            edits: vec![Replaced {
                old: edit.old_text,
                new: edit.new_text,
                all: edit.replace_all,
            }],
        });
        change(on, &self.volume, &self.r#ref, changes.collect()).await
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct Copy {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    #[schemars(description = REF)]
    pub r#ref: String,
    /// The file or folder to copy.
    pub from: String,
    /// Where the copy goes, in place of what is there. The same path if left out.
    pub to: Option<String>,
    /// The ref to copy it from. If left out, the one edited, or main of from_volume.
    pub from_ref: Option<String>,
    /// The volume to copy it from, if not the one edited.
    pub from_volume: Option<String>,
}

impl<H: Host> Asked<H> for Copy {
    const NAME: &str = "file_copy";
    const ABOUT: &str = "Copy a file or folder, from the same ref, another, or another volume. \
        With from_ref and no to, it restores what was there. The result gives the new ref.";
    const READS: bool = false;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.r#ref])
    }

    async fn answer(self, host: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let other = named(&self.from_volume).filter(|other| Some(*other) != named(&self.volume));
        let of = match (other, self.from_ref) {
            (None, None) if self.to.is_none() => {
                return Err("give to, from_ref, or both".to_owned().into());
            }
            (None, None) => None,
            (other, at) => {
                let at = at.unwrap_or_else(|| MAIN.into());
                let volume = other.or(named(&self.volume));
                let from = host.open(volume, &[&at]).await?;
                Some(Of {
                    caller: from.caller,
                    volume: from.volume,
                    at,
                })
            }
        };
        let copy = Change::Copy {
            to: self.to.unwrap_or_else(|| self.from.clone()),
            from: self.from,
            of,
        };
        change(on, &self.volume, &self.r#ref, vec![copy]).await
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct Delete {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    #[schemars(description = REF)]
    pub r#ref: String,
    /// The files and folders to delete.
    pub paths: Vec<String>,
}

impl<H: Host> Asked<H> for Delete {
    const NAME: &str = "file_delete";
    const ABOUT: &str = "Delete files or folders. The result gives the new ref; the old one \
        still has them.";
    const READS: bool = false;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.r#ref])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let changes = self.paths.into_iter().map(|path| Change::Delete { path });
        change(on, &self.volume, &self.r#ref, changes.collect()).await
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct Merge {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    /// The ref whose changes to bring in.
    pub from: String,
    /// The ref to bring them into. A branch moves to the result, if you can manage the volume
    /// and nothing conflicts. A snapshot stays as it is.
    pub into: String,
}

impl<H: Host> Asked<H> for Merge {
    const NAME: &str = "file_merge";
    const ABOUT: &str = "Combine what changed at two refs, as git merges branches. The result \
        gives the ref that has both, and any conflicts.";
    const READS: bool = false;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.from, &self.into])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let (from, into) = (&self.from, &self.into);
        let merged = on
            .all
            .merge(&on.caller, &on.volume, from, into, on.metadata.clone())
            .await?;
        let mut result = at(&self.volume, &merged.snapshot);
        if merged.moved {
            result["moved"] = json!(into);
        }
        if !merged.conflicts.is_empty() {
            result["conflicts"] = json!(merged.conflicts);
        }
        text(result.to_string())
    }
}

/// Makes `changes` at `at`, and answers with what they made.
async fn change(
    on: &Opened,
    volume: &Option<String>,
    at: &str,
    changes: Vec<Change>,
) -> Result<Vec<ContentBlock>, Failed> {
    let changed = on
        .all
        .change(&on.caller, &on.volume, at, changes, on.metadata.clone())
        .await;
    match changed {
        Ok(changed) => text(saved(volume, &changed).to_string()),
        Err(Error::Edit(path, Files::NoMatch)) => Err(Failed::Said(format!(
            "old_text is not in {path}. It must match the file exactly, spaces and line breaks \
             included. Nothing was changed."
        ))),
        Err(Error::Edit(path, Files::Matches(n))) => Err(Failed::Said(format!(
            "old_text is in {path} {n} times. Give more of the text around it, or set \
             replace_all. Nothing was changed."
        ))),
        Err(error) => Err(error.into()),
    }
}

/// What a tool that `changed` files of `volume` answers: the ref they are
/// at, and each file.
pub fn saved(volume: &Option<String>, changed: &Changed) -> Value {
    let files = changed.paths.iter().map(|(path, entry)| match entry {
        Some(entry) => entry.described(path),
        None if path.is_empty() => "everything".to_owned(),
        None => format!("{path} (deleted)"),
    });
    let mut result = at(volume, &changed.snapshot);
    result["changed"] = files.collect();
    result
}

fn at(volume: &Option<String>, snapshot: &str) -> Value {
    match named(volume) {
        Some(volume) => json!({ "volume": volume, "ref": snapshot }),
        None => json!({ "ref": snapshot }),
    }
}
