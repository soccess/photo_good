//! school-core: `school-server`와 `school-web`이 공유하는 공통 엔진.
//!
//! - [`db`] SQLite 스키마·병합(upsert)·검색·사진 BLOB (+구 DB 마이그레이션)
//! - [`xlsx`] `물품등록현황.xlsx` 파싱·기관명 탐지·Upsert 동기화
//! - [`image_proc`] EXIF 방향·리사이징·썸네일·QR 판독
//! - [`match_engine`] 초성 검색·Levenshtein/바이그램 유사도·연관 품명 점수
//! - [`semantic`] 초경량 CPU 의미 유사 검색 (ONNX 임베딩 + 내장 한국어 유의어)
//! - [`batch`] EXIF 군집화 -> 판별 -> 판독/매칭 -> 동반 귀속 파이프라인
//! - [`hwpx`] 불용결정조서 양식 기반 HWPX 생성 (100건 분할)
//! - [`export`] 결과 엑셀 출력

pub mod batch;
pub mod db;
pub mod error;
pub mod export;
pub mod hwpx;
pub mod image_proc;
pub mod match_engine;
pub mod model;
pub mod models;
pub mod semantic;
pub mod xlsx;

pub use db::Db;
pub use error::{CoreError, CoreResult};
pub use model::{Asset, Photo, RelatedAsset, SearchFilter};
