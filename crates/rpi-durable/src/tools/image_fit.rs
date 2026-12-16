//! Images entering a conversation, fitted to its model's limits by an
//! [`ImageProcessor`] before they are stored, so the transcript (and the
//! provider's prompt cache) never changes later (port of
//! `packages/durable/src/images/fit.ts` @ `fb0fe823`, durable `76c79d8bb`).
//!
//! A host's input before it is submitted ([`fit_image`], [`fit_images`]), and
//! the results of the model's tool calls ([`create_fit_images_extension`]).
//! No image codec is loaded from here; pass a processor.

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use rpi_ai::types::{ImageContent, Model, ToolResultContent};

use crate::chord::context::Context;
use crate::harness::types::{
    Extension, HookApi, HookHandlers, HookRegistration, ToolDiagnostic, ToolExecutionResult,
    ToolHookCall, ToolHooks,
};
use crate::tools::image::detect_supported_image_mime_type;
use crate::tools::image_processor::{ImageLimits, ImageProcessor, PreparedImage};

/// One image fitted by [`fit_image`], with notes for the model saying what
/// changed; or why it was left out.
#[derive(Debug, Clone, PartialEq)]
pub enum FittedImage {
    /// The image as the model takes it.
    Fitted {
        /// The prepared image.
        image: ImageContent,
        /// What changed, for the model.
        notes: Vec<String>,
    },
    /// Left out of the content, with a note saying why.
    Omitted { note: String },
}

/// What [`fit_images`] did: nothing, or the content with its images fitted
/// and notes for the model.
#[derive(Debug, Clone, PartialEq)]
pub enum FittedImages {
    /// Every image came back as it was.
    Unchanged,
    /// The content with its images fitted, and the notes for the model.
    Fitted {
        /// Text where it was, images replaced or left out.
        content: Vec<ToolResultContent>,
        /// Notes of the replaced and omitted images, in order.
        notes: Vec<String>,
    },
}

/// Input limits of `model`'s image input: its `inputLimits.images.resize`
/// or the defaults (upstream `imageLimits`).
pub fn image_limits(model: Option<&Model>) -> ImageLimits {
    let defaults = ImageLimits::default();
    let resize = model
        .and_then(|model| model.input_limits.as_ref())
        .and_then(|limits| limits.images.as_ref())
        .and_then(|images| images.resize.as_ref());
    ImageLimits {
        max_width: resize
            .and_then(|resize| resize.max_width)
            .unwrap_or(defaults.max_width),
        max_height: resize
            .and_then(|resize| resize.max_height)
            .unwrap_or(defaults.max_height),
        max_bytes: resize
            .and_then(|resize| resize.max_bytes)
            .unwrap_or(defaults.max_bytes),
    }
}

/// What preparing `image` changed, for the model (upstream `preparedNotes`).
pub fn prepared_notes(image: &PreparedImage) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(from) = &image.converted_from {
        notes.push(format!("Converted from {from} to {}.", image.mime_type));
    }
    if let Some((from_w, from_h, to_w, to_h)) = image.resized {
        let scale = (from_w as f64 / to_w as f64).max(0.01);
        notes.push(format!(
            "Resized from {from_w}x{from_h} to {to_w}x{to_h}. Multiply coordinates by {scale:.2} to map them to the original."
        ));
    }
    notes
}

/// The image in `bytes`, declared as `mime_type`, prepared by `processor` to
/// fit `limits`. Every image is decoded, as the coding agent's are: one the
/// provider would reject (damaged, or too large) never reaches the
/// transcript, where it would fail every later request. Its type is read from
/// its bytes, since providers reject a declared type that differs. An image
/// the processor cannot prepare is left out with a note.
pub fn fit_image(
    bytes: &[u8],
    mime_type: &str,
    limits: ImageLimits,
    processor: &dyn ImageProcessor,
) -> FittedImage {
    let Some(prepared) = processor.prepare(
        bytes,
        detect_supported_image_mime_type(bytes).unwrap_or(mime_type),
        limits,
    ) else {
        // The image is known to need preparing: keeping it would commit what
        // the provider rejects. The note carries that into the transcript.
        return omitted(mime_type, "");
    };
    let notes = prepared_notes(&prepared);
    FittedImage::Fitted {
        image: ImageContent {
            data: prepared.data,
            mime_type: prepared.mime_type,
        },
        notes,
    }
}

fn omitted(mime_type: &str, reason: &str) -> FittedImage {
    FittedImage::Omitted {
        note: format!(
            "An image ({mime_type}) cannot be prepared for the model and was left out{reason}."
        ),
    }
}

/// `content` with each image fitted by [`fit_image`] (malformed base64 is
/// left out as an image that cannot be prepared); text stays where it is.
/// [`FittedImages::Unchanged`] when every image came back as it was.
pub fn fit_images(
    content: &[ToolResultContent],
    limits: ImageLimits,
    processor: &dyn ImageProcessor,
) -> FittedImages {
    let mut fitted: Vec<ToolResultContent> = Vec::with_capacity(content.len());
    let mut notes = Vec::new();
    let mut changed = false;
    for item in content {
        let ToolResultContent::Image(image) = item else {
            fitted.push(item.clone());
            continue;
        };
        let result = match base64::engine::general_purpose::STANDARD.decode(&image.data) {
            // Wire input: a tool's base64 may be malformed.
            Err(error) => omitted(&image.mime_type, &format!(": {error}")),
            Ok(bytes) => fit_image(&bytes, &image.mime_type, limits, processor),
        };
        match result {
            FittedImage::Omitted { note } => {
                changed = true;
                notes.push(note);
            }
            FittedImage::Fitted {
                image: prepared,
                notes: image_notes,
            } => {
                if prepared.data == image.data && prepared.mime_type == image.mime_type {
                    fitted.push(ToolResultContent::Image(image.clone()));
                } else {
                    changed = true;
                    fitted.push(ToolResultContent::Image(prepared));
                    notes.extend(image_notes);
                }
            }
        }
    }
    if changed {
        FittedImages::Fitted {
            content: fitted,
            notes,
        }
    } else {
        FittedImages::Unchanged
    }
}

/// The `fit-images` extension: an `afterTool` hook that fits the images of
/// every result the model gets to the conversation model's current limits
/// ([`fit_images`]) before it is committed, whichever tool made them (an MCP
/// tool, code mode's `image()`), and says what changed in an `info`
/// diagnostic (code `image`). Hooks of extensions installed before it see the
/// images unfitted. Nested calls' results are left as they are: the program
/// that made the call gets them, not the model.
pub fn create_fit_images_extension(processor: Arc<dyn ImageProcessor>) -> Extension {
    Extension {
        name: "fit-images".to_string(),
        hooks: vec![HookRegistration {
            task: "pi.tool".to_string(),
            handlers: HookHandlers::Tool(Arc::new(FitImages { processor })),
        }],
        ..Extension::default()
    }
}

struct FitImages {
    processor: Arc<dyn ImageProcessor>,
}

#[async_trait]
impl ToolHooks for FitImages {
    async fn before_tool(
        &self,
        _call: &ToolHookCall,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<crate::harness::types::BeforeToolResult> {
        None
    }

    async fn after_tool(
        &self,
        call: &ToolHookCall,
        result: ToolExecutionResult,
        api: &dyn HookApi,
        context: &Context,
    ) -> Option<ToolExecutionResult> {
        if call.parent.is_some()
            || !result.output.as_ref().is_some_and(|output| {
                output
                    .iter()
                    .any(|item| matches!(item, ToolResultContent::Image(_)))
            })
        {
            return None;
        }
        let agent = api.agent(context).await.ok()?;
        let model = agent.model.and_then(|reference| {
            api.models()
                .get_model(&reference.provider, &reference.model_id)
        });
        let fitted = fit_images(
            result.output.as_deref()?,
            image_limits(model.as_ref()),
            self.processor.as_ref(),
        );
        let FittedImages::Fitted { content, notes } = fitted else {
            return None;
        };
        let mut diagnostics = result.diagnostics.clone().unwrap_or_default();
        if !notes.is_empty() {
            diagnostics.push(ToolDiagnostic {
                severity: crate::harness::types::DiagnosticSeverity::Info,
                code: Some("image".to_string()),
                message: notes.join(" "),
            });
        }
        Some(ToolExecutionResult {
            output: Some(content),
            diagnostics: Some(diagnostics),
            ..result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::image_processor::BuiltinImageProcessor;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::DynamicImage::new_rgb8(width, height);
        let mut bytes = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, image::ImageFormat::Png)
            .expect("encode png");
        bytes.into_inner()
    }

    fn image_item(bytes: &[u8]) -> ToolResultContent {
        ToolResultContent::Image(ImageContent {
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
            mime_type: "image/png".to_string(),
        })
    }

    #[test]
    fn image_limits_follow_the_model_or_the_defaults() {
        let defaults = ImageLimits::default();
        assert_eq!(image_limits(None), defaults);
        let model = rpi_ai::types::Model {
            id: "m".to_string(),
            name: "m".to_string(),
            api: rpi_ai::types::ApiKind::from("openai"),
            provider: "test".to_string(),
            base_url: "http://localhost".to_string(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![rpi_ai::types::InputModality::Text],
            input_limits: Some(rpi_ai::types::ModelInputLimits {
                max_request_bytes: None,
                images: Some(rpi_ai::types::ModelImageInputLimits {
                    resize: Some(rpi_ai::types::ModelImageResizeOptions {
                        max_width: Some(100),
                        max_height: Some(50),
                        max_bytes: Some(1000),
                        jpeg_quality: None,
                    }),
                    max_per_message: None,
                    max_per_request: None,
                }),
            }),
            cost: rpi_ai::types::ModelCost::default(),
            prompt_cache: None,
            context_window: 1,
            max_tokens: 1,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            headers: None,
            compat: None,
            rank: None,
            label: None,
        };
        assert_eq!(
            image_limits(Some(&model)),
            ImageLimits {
                max_width: 100,
                max_height: 50,
                max_bytes: 1000
            }
        );
    }

    #[test]
    fn fit_images_leaves_small_images_and_text_unchanged() {
        let processor = BuiltinImageProcessor;
        let small = png(10, 10);
        let content = vec![
            ToolResultContent::Text(rpi_ai::types::TextContent {
                text: "see".to_string(),
                text_signature: None,
            }),
            image_item(&small),
        ];
        assert_eq!(
            fit_images(&content, ImageLimits::default(), &processor),
            FittedImages::Unchanged
        );
    }

    #[test]
    fn fit_images_resizes_and_omits_what_cannot_be_prepared() {
        let processor = BuiltinImageProcessor;
        let big = png(3000, 1000);
        let damaged = image_item(b"not a png");
        let content = vec![image_item(&big), damaged];
        let FittedImages::Fitted { content, notes } =
            fit_images(&content, ImageLimits::default(), &processor)
        else {
            panic!("expected a change");
        };
        assert_eq!(content.len(), 1, "the damaged image is left out");
        let ToolResultContent::Image(image) = &content[0] else {
            panic!("the fitted item is an image");
        };
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .expect("base64");
        let fitted = image::load_from_memory(&decoded).expect("decode");
        assert!(fitted.width() <= 2000 && fitted.height() <= 2000);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0].starts_with("Resized from 3000x1000 to "),
            "{notes:?}"
        );
        assert!(
            notes[1].starts_with("An image (image/png) cannot be prepared"),
            "{notes:?}"
        );
    }

    #[test]
    fn fit_images_omits_malformed_base64() {
        let processor = BuiltinImageProcessor;
        let content = vec![ToolResultContent::Image(ImageContent {
            data: "***".to_string(),
            mime_type: "image/jpeg".to_string(),
        })];
        let FittedImages::Fitted { content, notes } =
            fit_images(&content, ImageLimits::default(), &processor)
        else {
            panic!("expected a change");
        };
        assert!(content.is_empty());
        assert!(
            notes[0].starts_with(
                "An image (image/jpeg) cannot be prepared for the model and was left out: "
            ),
            "{notes:?}"
        );
    }
    fn bmp(width: u32, height: u32) -> Vec<u8> {
        let row = (width * 3).div_ceil(4) * 4;
        let mut bytes = vec![0u8; 54 + (row * height) as usize];
        bytes[0] = b'B';
        bytes[1] = b'M';
        let len = bytes.len() as u32;
        bytes[2..6].copy_from_slice(&len.to_le_bytes());
        bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
        bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&(width as i32).to_le_bytes());
        bytes[22..26].copy_from_slice(&(height as i32).to_le_bytes());
        bytes[26..28].copy_from_slice(&1u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&24u16.to_le_bytes());
        bytes[34..38].copy_from_slice(&(row * height).to_le_bytes());
        for y in 0..height {
            for x in 0..width {
                let offset = 54 + y as usize * row as usize + x as usize * 3;
                bytes[offset] = 0;
                bytes[offset + 1] = 0;
                bytes[offset + 2] = 255;
            }
        }
        bytes
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        crc ^ 0xffff_ffff
    }

    fn apng(width: u32, height: u32) -> Vec<u8> {
        let png = png(width, height);
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&8u32.to_be_bytes());
        chunk.extend_from_slice(b"acTL");
        chunk.extend_from_slice(&2u32.to_be_bytes());
        chunk.extend_from_slice(&0u32.to_be_bytes());
        let crc = crc32(&chunk[4..]);
        chunk.extend_from_slice(&crc.to_be_bytes());
        let mut out = png[..33].to_vec();
        out.extend_from_slice(&chunk);
        out.extend_from_slice(&png[33..]);
        out
    }

    fn jpeg_ls() -> Vec<u8> {
        vec![
            0xff, 0xd8, 0xff, 0xf7, 0x00, 0x0b, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11,
            0x00, 0xff, 0xd9,
        ]
    }

    #[test]
    fn fit_image_bmp_converts_to_png_and_records_the_detected_source_type() {
        let processor = BuiltinImageProcessor;
        let FittedImage::Fitted { image, notes } =
            fit_image(&bmp(4, 4), "image/bmp", ImageLimits::default(), &processor)
        else {
            panic!("expected a fitted image");
        };
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(
            notes,
            vec!["Converted from image/bmp to image/png.".to_string()]
        );
    }

    #[test]
    fn fit_image_returns_a_jpeg_declared_as_png_as_unchanged_jpeg() {
        let processor = BuiltinImageProcessor;
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(4, 4)
            .write_to(&mut bytes, image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        let jpeg = bytes.into_inner();
        let FittedImage::Fitted { image, notes } =
            fit_image(&jpeg, "image/png", ImageLimits::default(), &processor)
        else {
            panic!("expected a fitted image");
        };
        assert_eq!(image.mime_type, "image/jpeg");
        assert_eq!(
            image.data,
            base64::engine::general_purpose::STANDARD.encode(&jpeg)
        );
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn fit_image_reencodes_an_apng_as_static_png_without_a_note() {
        let processor = BuiltinImageProcessor;
        let FittedImage::Fitted { image, notes } =
            fit_image(&apng(4, 4), "image/png", ImageLimits::default(), &processor)
        else {
            panic!("expected a fitted image");
        };
        assert_eq!(image.mime_type, "image/png");
        assert!(notes.is_empty(), "{notes:?}");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .expect("base64");
        assert_eq!(
            crate::tools::image::detect_supported_image_mime_type(&decoded),
            Some("image/png")
        );
    }

    #[test]
    fn fit_image_omits_jpeg_ls() {
        let processor = BuiltinImageProcessor;
        let result = fit_image(&jpeg_ls(), "image/jpeg", ImageLimits::default(), &processor);
        assert!(matches!(result, FittedImage::Omitted { .. }), "{result:?}");
    }
}
