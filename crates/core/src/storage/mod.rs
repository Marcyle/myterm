pub mod connection;
pub mod connection_tags;
pub mod manager;
pub mod migration;
pub mod models;
pub mod quick_command;
pub mod repository;
pub mod row_mapping;
pub mod sftp_favorite_path;
pub mod traits;

pub use connection_tags::*;
use gpui::App;
pub use manager::*;
pub use models::*;
pub use quick_command::*;
pub use repository::*;
pub use sftp_favorite_path::*;

pub fn init(cx: &mut App) {
    cx.set_global(ActiveConnections::new());
    manager::init(cx);
    repository::init(cx);
}
