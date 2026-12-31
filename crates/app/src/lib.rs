//! A window for everything that ordinary people need: it runs a node, keeps a
//! wallet and mines.

mod app;
pub mod backend;
mod front;
pub mod look;

pub use app::App;
pub use front::Front;
