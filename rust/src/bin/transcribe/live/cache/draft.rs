use super::storage::{
    create_file, identity, open_draft_for_update, open_owned, read_json, unlink_matching,
    unlink_owned, write_json,
};
use super::{Interval, Result};
use crate::attribution::model::new_id;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const RECEIPT: &str = "live-draft.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    token: String,
    file_id: (u32, u64),
}

impl Receipt {
    fn path(meta: &Interval, token: &str) -> Result<PathBuf> {
        if !token
            .strip_prefix("draft_")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err("Invalid live draft receipt".into());
        }
        Ok(meta
            .output
            .join(format!("Transcript-{}-{token}.partial.txt", meta.interval)))
    }

    fn create(owner: &Path, meta: &Interval) -> Result<Self> {
        fs::create_dir_all(&meta.output).map_err(|e| e.to_string())?;
        let token = new_id("draft")?;
        let path = Self::path(meta, &token)?;
        let file = create_file(&path)?;
        let file_id = identity(&file)?;
        drop(file);
        let receipt = Self { token, file_id };
        if let Err(error) = write_json(owner, RECEIPT, &receipt) {
            let _ = unlink_matching(&path, Some(file_id));
            return Err(error);
        }
        Ok(receipt)
    }

    fn verify(&self, file: &File, offset: u64) -> Result<()> {
        if identity(file)? != self.file_id
            || file.metadata().map_err(|e| e.to_string())?.len() != offset
        {
            return Err("Live draft identity or length changed".into());
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Draft {
    receipt: Option<Receipt>,
    offset: u64,
    current: bool,
}

impl Draft {
    pub(super) fn readable_path(&self, meta: &Interval) -> Option<PathBuf> {
        let receipt = self.receipt.as_ref().filter(|_| self.current)?;
        let path = Receipt::path(meta, &receipt.token).ok()?;
        receipt
            .verify(&open_owned(&path, false).ok()?, self.offset)
            .ok()?;
        Some(path)
    }

    pub(super) fn sync(&mut self, owner: &Path, meta: &Interval, text: &mut File, end: u64) {
        if !self.current || self.offset != end {
            self.current = self.copy_committed(owner, meta, text, end).is_ok();
        }
    }

    fn copy_committed(
        &mut self,
        owner: &Path,
        meta: &Interval,
        text: &mut File,
        end: u64,
    ) -> Result<()> {
        let receipt = match &mut self.receipt {
            Some(receipt) => receipt,
            None => self.receipt.insert(Receipt::create(owner, meta)?),
        };
        let path = Receipt::path(meta, &receipt.token)?;
        let mut output = open_draft_for_update(&path)?;
        receipt.verify(&output, self.offset)?;
        let remaining = end
            .checked_sub(self.offset)
            .ok_or("Invalid live draft offset")?;
        text.seek(SeekFrom::Start(self.offset))
            .map_err(|e| e.to_string())?;
        output
            .seek(SeekFrom::Start(self.offset))
            .map_err(|e| e.to_string())?;
        match io::copy(&mut text.take(remaining), &mut output) {
            Ok(n) if n == remaining => {
                self.offset = end;
                Ok(())
            }
            result => {
                let _ = output.set_len(self.offset);
                Err(result
                    .err()
                    .map_or_else(|| "Live draft copy was short".into(), |e| e.to_string()))
            }
        }
    }
}

pub(super) fn clear(owner: &Path, meta: &Interval, require_destination: bool) -> Result<()> {
    let record = owner.join(RECEIPT);
    match fs::symlink_metadata(&record) {
        Ok(_) => (),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    }
    let remove = || -> Result<()> {
        let receipt: Receipt = read_json(&record)?;
        let path = Receipt::path(meta, &receipt.token)?;
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_file() => unlink_matching(&path, Some(receipt.file_id)),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    };
    let result = remove();
    // An unavailable old destination must not block a redirect or explicit discard.
    if require_destination {
        result?;
    }
    unlink_owned(&record)
}
