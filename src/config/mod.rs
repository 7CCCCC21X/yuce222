//! 配置：环境变量 + 控制台保存的值，合并后整体校验一次再生效。
//! 变量名、默认值、继承关系、校验规则沿用原项目，旧的配置可以直接搬过来。
mod app;
pub mod keys;
pub mod names;
mod preopen;
pub(crate) mod read;

pub use app::{read_secret_files, AccountIdentity, Config, DbSync, LiveMode, Secrets, WebAuth, SECRET_NAMES};
pub use preopen::{
    ladder_text, own_pick, timing_problem, CardSet, Level, Own, PreopenSettings, Timing, UsHours, WeekendMode, MAX_LEVELS, MIN_LIFE_S,
    OPEN_FIRST_MINUTES, US_SESSIONS,
};
pub use read::Env;
