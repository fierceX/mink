//! Runtime adapters for the independent configuration schema.
use crate::runtime::{
    ImageDetail, ImageInputCapability, ImageLimitsOverrides, OpenAiChatImageUrlLimits,
};
pub use mink_config::*;
/// Parse `image_input = "on" | "off"` from TOML/env into the explicit
/// capability override.
pub fn parse_image_input(value: &str) -> anyhow::Result<ImageInputCapability> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Ok(ImageInputCapability::OpenAiChatImageUrl(
            OpenAiChatImageUrlLimits::default(),
        )),
        "off" | "false" | "0" => Ok(ImageInputCapability::Unsupported),
        other => anyhow::bail!("invalid image_input {other:?}: expected \"on\" or \"off\""),
    }
}

/// Parse the `[provider.image]` TOML section into per-field overrides.
pub fn parse_image_limits(file: &ImageConfigFile) -> anyhow::Result<Option<ImageLimitsOverrides>> {
    let detail = match file.detail.as_deref() {
        None => None,
        Some(value) => Some(match value.trim().to_ascii_lowercase().as_str() {
            "high" => ImageDetail::High,
            "low" => ImageDetail::Low,
            other => anyhow::bail!("invalid image.detail {other:?}: expected \"high\" or \"low\""),
        }),
    };
    let parse_u64 = |name: &str, value: &str| -> anyhow::Result<u64> {
        parse_size_bytes(value)
            .map(|n| n as u64)
            .map_err(|_| anyhow::anyhow!("invalid image.{name} {value:?}: expected a byte count"))
    };
    let max_image_bytes_per_request = match file.max_image_bytes_per_request.as_deref() {
        None => None,
        Some(value) => Some(parse_u64("max_image_bytes_per_request", value)?),
    };
    let max_image_bytes = match file.max_image_bytes.as_deref() {
        None => None,
        Some(value) => Some(parse_u64("max_image_bytes", value)?),
    };
    let max_pixels = match file.max_pixels.as_deref() {
        None => None,
        Some(value) => Some(parse_u64("max_pixels", value)?),
    };
    let overrides = ImageLimitsOverrides {
        detail,
        max_images_per_request: file.max_images_per_request,
        max_image_bytes_per_request,
        max_image_bytes,
        max_dimension: file.max_dimension,
        max_pixels,
    };
    Ok((!overrides.is_empty()).then_some(overrides))
}

#[path = "config_file_layers.rs"]
pub mod layers;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_config_accepts_independent_switches() {
        assert!(
            parse_config_file(
                "[web]\nclient = true\nnative_search = false\nnative_read_url = true\n"
            )
            .is_ok()
        );
        assert!(parse_config_file("[web]\nunknown = true\n").is_err());
    }

    #[test]
    fn shared_schema_keeps_explicit_empty_tool_list_and_rejects_unknown_fields() {
        let parsed = parse_config_file("[tools]\nenabled_tools = []\n").unwrap();
        assert_eq!(parsed.tools.enabled_tools, Some(Vec::new()));
        assert!(parse_config_file("[tools]\nenabled_tools = []\nunknown = true\n").is_err());
    }

    #[test]
    fn shared_schema_accepts_multimodal_and_recovery_sections() {
        let parsed = parse_config_file(
            "[provider]\nimage_input = 'on'\n\n[provider.image]\nmax_images_per_request = 2\n\n[recovery]\nrequest_max_retries = 3\n",
        )
        .unwrap();
        assert_eq!(parsed.provider.image_input.as_deref(), Some("on"));
        assert_eq!(parsed.provider.image.max_images_per_request, Some(2));
        assert_eq!(parsed.recovery.request_max_retries, Some(3));
    }
}
