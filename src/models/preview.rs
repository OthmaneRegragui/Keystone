use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// What a stored preview represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewKind {
    /// Raster thumbnail (served as the stored `mime_type`, currently JPEG).
    Thumbnail,
    /// Extracted UTF-8 text excerpt.
    Text,
}

impl PreviewKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Thumbnail => "thumbnail",
            Self::Text => "text",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "thumbnail" => Some(Self::Thumbnail),
            "text" => Some(Self::Text),
            _ => None,
        }
    }
}

/// Lifecycle state of a preview row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewStatus {
    Pending,
    Ready,
    Unsupported,
    Failed,
}

impl PreviewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Unsupported => "unsupported",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "ready" => Some(Self::Ready),
            "unsupported" => Some(Self::Unsupported),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// A derived preview for a physical file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilePreview {
    pub id: Uuid,
    pub file_id: Uuid,
    pub kind: PreviewKind,
    pub status: PreviewStatus,
    pub mime_type: Option<String>,
    pub content: Option<Vec<u8>>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl FilePreview {
    /// Text content, decoded lossily. Only meaningful for `PreviewKind::Text`.
    pub fn text(&self) -> Option<String> {
        self.content
            .as_ref()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kind_roundtrip() {
        assert_eq!(PreviewKind::parse("thumbnail"), Some(PreviewKind::Thumbnail));
        assert_eq!(PreviewKind::parse("text"), Some(PreviewKind::Text));
        assert_eq!(PreviewKind::parse("other"), None);
        assert_eq!(PreviewKind::Thumbnail.as_str(), "thumbnail");
        assert_eq!(PreviewKind::Text.as_str(), "text");
    }

    #[test]
    fn test_status_roundtrip() {
        for status in [
            PreviewStatus::Pending,
            PreviewStatus::Ready,
            PreviewStatus::Unsupported,
            PreviewStatus::Failed,
        ] {
            assert_eq!(PreviewStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(PreviewStatus::parse("bogus"), None);
    }

    #[test]
    fn test_text_lossy() {
        let now = Utc::now();
        let preview = FilePreview {
            id: Uuid::new_v4(),
            file_id: Uuid::new_v4(),
            kind: PreviewKind::Text,
            status: PreviewStatus::Ready,
            mime_type: Some("text/plain".into()),
            content: Some(vec![b'h', b'i', 0xff]),
            error: None,
            created_at: now,
            updated_at: now,
        };
        assert_eq!(preview.text().as_deref(), Some("hi\u{fffd}"));
    }
}
