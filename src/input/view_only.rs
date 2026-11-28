use super::{Control, Display};

const MESSAGE: &str =
    "This host supports viewing only. Remote control is available on Windows and macOS hosts.";

pub(super) fn display() -> Result<Display, String> {
    Err(MESSAGE.into())
}
pub(super) fn check_permission() -> Result<(), String> {
    Err(MESSAGE.into())
}
pub(super) fn move_pointer(_: (f64, f64), _: Display, _: &[Control]) -> Result<(), String> {
    Err(MESSAGE.into())
}
pub(super) fn move_relative(_: i16, _: i16, _: Display, _: &[Control]) -> Result<(), String> {
    Err(MESSAGE.into())
}
pub(super) fn wheel(_: i32, _: i32, _: &[Control]) -> Result<(), String> {
    Err(MESSAGE.into())
}
pub(super) fn repeat_key(_: u16, _: &[Control]) -> Result<(), String> {
    Err(MESSAGE.into())
}
pub(super) fn control(
    _: Control,
    _: bool,
    _: Option<(f64, f64)>,
    _: Display,
    _: &[Control],
) -> Result<(), String> {
    Err(MESSAGE.into())
}
