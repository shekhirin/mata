pub mod collection;
pub mod error;
pub mod platform;
pub mod schema;
pub mod sidecar;
pub mod template;

pub use collection::{
    CardRecord, Collection, DeckRecord, NewNote, NoteRecord, NotetypeRecord, ReviewLogRecord,
};
pub use error::{MataError, MataResult};
pub use platform::{Clock, DeterministicClock, DeterministicRng, IdGenerator, Rng};
pub use schema::{ANKI_SCHEMA_V18_TABLES, ANKI_SCHEMA_VERSION, verify_schema_v18};
pub use sidecar::{RwkvStateRecord, SidecarStore};
pub use template::{RenderContext, TEMPLATE_DEPTH_MAX, TEMPLATE_OUTPUT_BYTES_MAX, render_template};
