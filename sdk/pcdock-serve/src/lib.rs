//! Связь с демоном: один протокол, четыре трубы.
//!
//! - `protocol`: сообщения JSON + бинарные пакеты с шапкой;
//! - `server`: TCP, веб-сокеты, unix-сокет / именованный пайп поверх демона.

pub mod device;
pub mod files;
pub mod protocol;
pub mod record;
pub mod server;
pub mod ui;

pub use device::{AdbDevice, DeviceBackend, DeviceOp};
pub use files::{FileBackend, FileOptions, FileTransferState, FileWriter};
pub use protocol::{ClientMsg, ServerMsg};
pub use server::{Serve, PROTOCOL_VERSION};
pub use ui::Selector;
