//! `mantle.outputs`: every connected screen, and changes to them that revert unless kept. ADR-0206
//! left display power to the config; a countdown has to outlive a Renderer crash, so this is here.

mod journal;
mod kept;
mod model;

pub use model::{Change, Head, Mode, Outcome};
