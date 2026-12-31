#[derive(Debug)]
pub enum LoadError {
    NotFound,
    PermissionDenied,
    CorruptHeader,
}
pub fn load() -> Result<(), LoadError> {
    Err(LoadError::CorruptHeader)
}
