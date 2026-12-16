//! Raitaru Agent와 서버가 주고받는 데이터 형식.

pub mod agent;
pub mod telemetry;

pub use telemetry::{SCHEMA_VERSION, Telemetry, TelemetryAck};
