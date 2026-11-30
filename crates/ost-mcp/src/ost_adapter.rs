//! `impl Mailbox for ost::Store` — the thin adapter `docs/adr/0001-mailbox-backend-trait.md`
//! calls for. `ost::Store` itself is untouched; only ids get widened here, at
//! the boundary, from the OST reader's native `u32` NID to the trait's `i64`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mailbox::{Attachment, Error, Folder, Mailbox, Message, MessageRow, Recipient, Result};

/// Minimum time between two reopens. Outlook commits to a syncing OST many
/// times a second, and one SQL query fans out into a call per folder, so
/// without a floor a busy store would be re-walked once per folder. Mail
/// that lands inside the window shows up on the next call after it.
const MIN_RELOAD_INTERVAL: Duration = Duration::from_secs(2);

/// An OST/PST that follows the live file.
///
/// `ost::Store` reads the NBT and BBT into memory and maps the file at its
/// size at open, so on its own it is a snapshot: a long-lived MCP server
/// would never see mail that arrived after it started, and could even
/// follow stale BTree entries into pages Outlook has since reused. This
/// wrapper reopens the store whenever the file has been committed to since
/// the last open (`ost::Pff::root_stamp`) or has changed size, the OST
/// counterpart of the `HxStore.hxd` reload in `crates/mac-outlook`.
///
/// NIDs are persistent node ids, so an id a caller got before a reload
/// still names the same message after it.
pub struct OstMailbox {
    path: PathBuf,
    slot: Mutex<Snapshot>,
}

struct Snapshot {
    store: Arc<ost::Store>,
    len: Option<u64>,
    loaded: Instant,
}

impl OstMailbox {
    pub fn open(path: &Path) -> ost::Result<OstMailbox> {
        let path = path.to_path_buf();
        let snap = Self::load(&path)?;
        Ok(OstMailbox {
            path,
            slot: Mutex::new(snap),
        })
    }

    fn load(path: &Path) -> ost::Result<Snapshot> {
        // Size before the open: a write that lands during it leaves a stale
        // size, so the next check reopens rather than missing it.
        let len = std::fs::metadata(path).ok().map(|m| m.len());
        Ok(Snapshot {
            store: Arc::new(ost::Store::open(path)?),
            len,
            loaded: Instant::now(),
        })
    }

    /// The current store, reopened first if the file has moved on.
    ///
    /// A failed reopen is not an error: Outlook may be mid-commit, so the
    /// previous snapshot is kept and the next call tries again.
    fn store(&self) -> Arc<ost::Store> {
        self.store_with_interval(MIN_RELOAD_INTERVAL)
    }

    fn store_with_interval(&self, min_interval: Duration) -> Arc<ost::Store> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.loaded.elapsed() >= min_interval && self.is_stale(&slot) {
            match Self::load(&self.path) {
                Ok(fresh) => *slot = fresh,
                Err(e) => {
                    eprintln!("ost-mcp: reopening {} failed, keeping the previous snapshot: {e}", self.path.display());
                    // Don't retry on every call while the file is mid-write.
                    slot.loaded = Instant::now();
                }
            }
        }
        slot.store.clone()
    }

    fn is_stale(&self, slot: &Snapshot) -> bool {
        let len = std::fs::metadata(&self.path).ok().map(|m| m.len());
        len != slot.len || slot.store.pff.is_stale()
    }
}

fn conv_err(e: ost::Error) -> Error {
    match e {
        ost::Error::Io(io) => Error::Io(io),
        ost::Error::Format(m) => Error::Format(m),
        ost::Error::Unsupported(m) => Error::Unsupported(m),
        ost::Error::NotFound(m) => Error::NotFound(m),
    }
}

fn conv_attachment(a: ost::Attachment) -> Attachment {
    Attachment {
        id: a.nid as i64,
        filename: a.filename,
        mime: a.mime,
        content_id: a.content_id,
        declared_size: a.declared_size.map(i64::from),
        data_len: a.data_len,
    }
}

impl Mailbox for OstMailbox {
    fn kind(&self) -> &'static str {
        match self.store().pff.ver {
            36 => "ost-v36",
            23 => "ost-v23",
            _ => "ost-other",
        }
    }

    fn display_name(&self) -> Option<String> {
        self.store().display_name()
    }

    fn folders(&self) -> Result<Vec<Folder>> {
        Ok(self
            .store()
            .folders()
            .map_err(conv_err)?
            .into_iter()
            .map(|f| Folder {
                id: f.nid as i64,
                parent_id: (f.parent_nid != 0).then_some(f.parent_nid as i64),
                name: Some(f.name),
                path: f.path,
                item_count: f.item_count.map(i64::from),
                unread_count: f.unread_count.map(i64::from),
                has_subfolders: f.has_subfolders,
                is_search_folder: ost::store::nid_type(f.nid) != ost::store::NID_TYPE_NORMAL_FOLDER,
            })
            .collect())
    }

    fn messages(&self, folder_id: i64) -> Result<Vec<MessageRow>> {
        Ok(self
            .store()
            .messages(folder_id as u32)
            .map_err(conv_err)?
            .into_iter()
            .map(|m| MessageRow {
                id: m.nid as i64,
                folder_id: m.folder_nid as i64,
                subject: m.subject,
                sender_name: m.sender_name,
                sender_email: m.sender_email,
                delivered_us: m.delivered_us,
                submitted_us: m.submitted_us,
                modified_us: m.modified_us,
                size: m.size.map(i64::from),
                unread: m.unread,
                has_attachments: m.has_attachments,
                message_class: m.message_class,
            })
            .collect())
    }

    fn message(&self, id: i64) -> Result<Message> {
        let m = self.store().message(id as u32).map_err(conv_err)?;
        Ok(Message {
            id: m.nid as i64,
            subject: m.subject,
            sender_name: m.sender_name,
            sender_email: m.sender_email,
            display_to: m.display_to,
            display_cc: m.display_cc,
            display_bcc: m.display_bcc,
            delivered_us: m.delivered_us,
            submitted_us: m.submitted_us,
            modified_us: m.modified_us,
            size: m.size.map(i64::from),
            unread: m.unread,
            message_class: m.message_class,
            internet_message_id: m.internet_message_id,
            conversation_topic: m.conversation_topic,
            body_plain: m.body_plain,
            body_html: m.body_html,
            body_rtf: m.body_rtf,
            recipients: m
                .recipients
                .into_iter()
                .map(|r| Recipient {
                    kind: r.kind,
                    name: r.name,
                    email: r.email,
                })
                .collect(),
            attachments: m.attachments.into_iter().map(conv_attachment).collect(),
        })
    }

    fn attachments(&self, message_id: i64) -> Result<Vec<Attachment>> {
        Ok(self
            .store()
            .attachments(message_id as u32)
            .map_err(conv_err)?
            .into_iter()
            .map(conv_attachment)
            .collect())
    }

    fn attachment_bytes(&self, message_id: i64, attachment_id: i64) -> Result<Vec<u8>> {
        self.store()
            .attachment_bytes(message_id as u32, attachment_id as u32)
            .map_err(conv_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    /// The same minimal v23 PFF as `ost::ndb`'s tests: header, then empty
    /// NBT and BBT leaf pages at 0x400 and 0x600.
    fn empty_pff() -> Vec<u8> {
        let mut f = vec![0u8; 0x800];
        f[0..4].copy_from_slice(b"!BDN");
        f[8..10].copy_from_slice(&0x4F53u16.to_le_bytes());
        f[10..12].copy_from_slice(&23u16.to_le_bytes());
        f[0xB8..0xC0].copy_from_slice(&0x800u64.to_le_bytes());
        f[0xD8..0xE0].copy_from_slice(&4u64.to_le_bytes());
        f[0xE0..0xE8].copy_from_slice(&0x400u64.to_le_bytes());
        f[0xE8..0xF0].copy_from_slice(&8u64.to_le_bytes());
        f[0xF0..0xF8].copy_from_slice(&0x600u64.to_le_bytes());
        for page in [0x400, 0x600] {
            f[page + 490] = 32;
        }
        f
    }

    fn write_at(path: &Path, offset: u64, bytes: &[u8]) {
        let mut w = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        w.seek(SeekFrom::Start(offset)).unwrap();
        w.write_all(bytes).unwrap();
    }

    #[test]
    fn reopens_after_a_commit_and_keeps_the_old_snapshot_on_a_bad_one() {
        let path = std::env::temp_dir().join(format!("ost-mcp-reload-{}.ost", std::process::id()));
        std::fs::write(&path, empty_pff()).unwrap();
        let mb = OstMailbox::open(&path).unwrap();

        let first = mb.store_with_interval(Duration::ZERO);
        assert!(Arc::ptr_eq(&first, &mb.store_with_interval(Duration::ZERO)), "unchanged file: same snapshot");

        // A commit: new NBT root BID, file grown by a page.
        write_at(&path, 0xD8, &12u64.to_le_bytes());
        write_at(&path, 0x800, &[0u8; 0x200]);
        let second = mb.store_with_interval(Duration::ZERO);
        assert!(!Arc::ptr_eq(&first, &second), "committed file: reopened");
        assert!(!second.pff.is_stale());
        assert_eq!(second.pff.len(), 0xA00, "the new mapping covers the grown file");

        // Within the interval nothing is reopened even though the file moved.
        write_at(&path, 0xD8, &16u64.to_le_bytes());
        assert!(Arc::ptr_eq(&second, &mb.store_with_interval(Duration::from_secs(3600))));

        // A commit caught half-written (NBT root past EOF) does not open, so
        // the previous snapshot stays in service.
        write_at(&path, 0xE0, &0xF000u64.to_le_bytes());
        assert!(Arc::ptr_eq(&second, &mb.store_with_interval(Duration::ZERO)));

        std::fs::remove_file(&path).ok();
    }
}
