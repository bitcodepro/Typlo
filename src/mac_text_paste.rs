use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSString};
use std::io;

type Item = ProtocolObject<dyn NSPasteboardWriting>;
const TRANSIENT: &str = "org.nspasteboard.TransientType";

pub(super) struct Prepared {
    board: Retained<NSPasteboard>,
    saved: Vec<Retained<Item>>,
    item: Retained<Item>,
    version: isize,
    marker: Retained<NSString>,
    marker_type: Retained<NSString>,
}

impl Prepared {
    pub(super) fn new(text: &str) -> io::Result<Self> {
        Self::prepare(NSPasteboard::generalPasteboard(), text)
    }

    fn prepare(board: Retained<NSPasteboard>, text: &str) -> io::Result<Self> {
        let version = board.changeCount();
        let mut saved = Vec::new();
        let mut bytes = 0usize;
        if let Some(items) = board.pasteboardItems() {
            for index in 0..items.count() {
                let item = items.objectAtIndex(index);
                let copy = NSPasteboardItem::new();
                let types = item.types();
                for index in 0..types.count() {
                    let kind = types.objectAtIndex(index);
                    if matches!(
                        kind.to_string().as_str(),
                        "org.nspasteboard.ConcealedType"
                            | "com.apple.pasteboard.promised-file-url"
                            | "com.apple.pasteboard.promised-file-content-type"
                    ) {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Cannot temporarily replace protected or promised clipboard data",
                        ));
                    }
                    let data = item.dataForType(&kind).ok_or_else(clipboard_error)?;
                    bytes = bytes.saturating_add(data.length());
                    if bytes > 32 * 1024 * 1024 || !copy.setData_forType(&data, &kind) {
                        return Err(clipboard_error());
                    }
                }
                saved.push(ProtocolObject::from_retained(copy));
            }
        }
        if board.changeCount() != version {
            return Err(changed());
        }
        let item = NSPasteboardItem::new();
        let marker_type = NSString::from_str(TRANSIENT);
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
        let marker = NSString::from_str(&u64::from_ne_bytes(random).to_string());
        if !item.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString })
            || !item.setString_forType(&marker, &marker_type)
        {
            return Err(clipboard_error());
        }
        Ok(Self {
            board,
            saved,
            item: ProtocolObject::from_retained(item),
            version,
            marker,
            marker_type,
        })
    }

    pub(super) fn stage(self) -> io::Result<Staged> {
        if self.board.changeCount() != self.version {
            return Err(changed());
        }
        let empty_version = self.board.clearContents();
        if !self
            .board
            .writeObjects(&NSArray::from_slice(&[&*self.item]))
        {
            if self.board.changeCount() == empty_version {
                self.restore();
            }
            return Err(clipboard_error());
        }
        let staged = Staged {
            version: self.board.changeCount(),
            paste: self,
        };
        staged.verify()?;
        Ok(staged)
    }

    fn restore(&self) {
        if !self.saved.is_empty()
            && !self
                .board
                .writeObjects(&NSArray::from_retained_slice(&self.saved))
        {
            crate::runtime_error!("Typlo could not restore the previous clipboard data");
        }
    }
}

pub(super) struct Staged {
    paste: Prepared,
    version: isize,
}

impl Staged {
    pub(super) fn verify(&self) -> io::Result<()> {
        if self.paste.board.changeCount() != self.version
            || self
                .paste
                .board
                .stringForType(&self.paste.marker_type)
                .as_deref()
                != Some(&*self.paste.marker)
        {
            return Err(changed());
        }
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.verify().is_ok() && self.paste.board.changeCount() == self.version {
            self.paste.board.clearContents();
            self.paste.restore();
        }
    }
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "Clipboard changed before text could be pasted",
    )
}

fn clipboard_error() -> io::Error {
    io::Error::other("The previous clipboard contents could not be preserved")
}

#[cfg(test)]
#[test]
fn long_multiline_paste_preserves_existing_text_and_yields_to_a_new_copy() {
    let board = NSPasteboard::pasteboardWithUniqueName();
    let kind = unsafe { NSPasteboardTypeString };
    board.clearContents();
    assert!(board.setString_forType(&NSString::from_str("Original clipboard"), kind));
    let text = "This snippet is longer than 20 units\nwith a second line.";
    let staged = Prepared::prepare(board.clone(), text)
        .unwrap()
        .stage()
        .unwrap();
    assert_eq!(board.stringForType(kind).unwrap().to_string(), text);
    drop(staged);
    assert_eq!(
        board.stringForType(kind).unwrap().to_string(),
        "Original clipboard"
    );

    let staged = Prepared::prepare(board.clone(), text)
        .unwrap()
        .stage()
        .unwrap();
    board.clearContents();
    assert!(board.setString_forType(&NSString::from_str("New copy"), kind));
    assert!(staged.verify().is_err());
    drop(staged);
    assert_eq!(board.stringForType(kind).unwrap().to_string(), "New copy");
    board.clearContents();
}
