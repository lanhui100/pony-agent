use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TurnInputImage {
    pub data_url: String,
    pub mime_type: String,
    pub name: Option<String>,
}

impl TurnInputImage {
    pub fn base64_data(&self) -> Option<&str> {
        self.data_url.split_once(',').map(|(_, payload)| payload)
    }

    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    pub fn payload_size_bytes(&self) -> u64 {
        self.data_url.len() as u64
    }
}
