use crate::protocol::Result;
use std::path::PathBuf;

pub const USER_DATA_DIR: &str = "SteamFrame6GHzTool";

pub fn user_data_directory() -> Result<PathBuf> {
    dirs::data_local_dir()
        .map(|root| root.join(USER_DATA_DIR))
        .ok_or_else(|| "无法获取 Windows LocalAppData 目录".into())
}
