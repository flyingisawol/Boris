//! Boris core: document model, Nostr event types, highlight anchoring.
//! No I/O, no UI — everything here is pure and unit-tested.

pub mod anchor;
pub mod document;
pub mod events;
pub mod note;

pub use document::{Block, BlockKind, Document, Meta, Span, Style, TextLayout};
pub use events::{EventTemplate, Highlight, ItemTarget, LongForm, RawEvent, ReadingItem, WebBookmark};
