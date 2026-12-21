//! Raitaru Agent 라이브러리(바이너리와 통합 테스트가 같이 쓴다).
//!
//! 흐름: 5초 monotonic 수집 → [`window::Aggregator`]로 창 통계 → [`sender::run`]이 버퍼를 거쳐 전송.
//! 생존 신호는 [`heartbeat::run`]이 따로 보낸다.

mod aggregate;
pub mod backoff;
pub mod buffer;
pub mod config;
pub mod enroll;
pub mod heartbeat;
pub mod sender;
pub mod window;
