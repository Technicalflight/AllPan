use serde::ser::{SerializeStruct, Serializer};
use serde::Serialize;

pub type Result<T, E = AppError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// 凭据无效或已过期，前端应提示用户重新填写
    #[error("登录失效：{0}")]
    Auth(String),
    #[error("网盘接口返回错误：{0}")]
    Api(String),
    /// 构造时去掉了 URL：蓝奏云等把 token 放在查询串里，带上会出现在提示和日志里
    #[error("网络请求失败：{0}")]
    Network(reqwest::Error),
    #[error("{0}")]
    Invalid(String),
    /// 网盘要求这次登录做短信验证，前端据此切换到验证码登录
    #[error("{0}")]
    SmsRequired(String),
    #[error("找不到网盘账号 {0}")]
    DriveNotFound(String),
    #[error("{0}暂未支持")]
    Unsupported(&'static str),
    #[error("系统凭据存储出错：{0}")]
    Keyring(#[from] keyring::Error),
    #[error("读写文件失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("数据格式错误：{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Internal(String),
    /// 传输被暂停或移除
    #[error("已取消")]
    Cancelled,
}

impl From<reqwest::Error> for AppError {
    fn from(e: reqwest::Error) -> Self {
        Self::Network(e.without_url())
    }
}

impl AppError {
    fn code(&self) -> &'static str {
        match self {
            Self::Auth(_) => "auth",
            Self::Api(_) => "api",
            Self::Network(_) => "network",
            Self::Invalid(_) => "invalid",
            Self::SmsRequired(_) => "smsRequired",
            Self::DriveNotFound(_) => "notFound",
            Self::Unsupported(_) => "unsupported",
            Self::Cancelled => "cancelled",
            Self::Keyring(_) | Self::Io(_) | Self::Json(_) | Self::Internal(_) => "internal",
        }
    }
}

/// 前端 invoke 失败时拿到 `{ code, message }`，按 code 区分处理（如 auth 时引导重新登录）。
impl Serialize for AppError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("AppError", 2)?;
        s.serialize_field("code", self.code())?;
        s.serialize_field("message", &self.to_string())?;
        s.end()
    }
}
