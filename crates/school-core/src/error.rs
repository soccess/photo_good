//! 공통 오류 타입.

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("DB 오류: {0}")]
    Db(String),
    #[error("엑셀 오류: {0}")]
    Excel(String),
    #[error("이미지 오류: {0}")]
    Image(String),
    #[error("HWPX 오류: {0}")]
    Hwpx(String),
    #[error("IO 오류: {0}")]
    Io(String),
    #[error("파일을 찾을 수 없음: {0}")]
    NotFound(String),
}

impl From<rusqlite::Error> for CoreError {
    fn from(e: rusqlite::Error) -> Self {
        CoreError::Db(e.to_string())
    }
}
impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        CoreError::Io(e.to_string())
    }
}
impl From<zip::result::ZipError> for CoreError {
    fn from(e: zip::result::ZipError) -> Self {
        CoreError::Hwpx(e.to_string())
    }
}

pub type CoreResult<T> = Result<T, CoreError>;
