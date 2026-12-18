use codex_code_mode::CodeModeToolResult;
use codex_exec_server::GetMetadataOptions;
use codex_exec_server::ReadFileOptions;
use codex_protocol::items::ImageViewItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::openai_models::InputModality;
use codex_utils_image::MAX_BOUNDED_PROMPT_IMAGE_BYTES;
use codex_utils_image::MAX_SANITIZED_IMAGE_BYTES;
use codex_utils_image::PromptImageDecoder;
use codex_utils_image::data_url_from_bytes;
use serde::Deserialize;

use crate::function_tool::FunctionCallError;
use crate::image_preparation::ImagePreparationMode;
use crate::image_preparation::PreparedInlineImage;
use crate::image_preparation::resize_image;
use crate::original_image_detail::can_request_original_image_detail;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::ToolEnvironmentArgs;
use crate::tools::handlers::function_tool_environment;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::selected_executor;
use crate::tools::handlers::view_image_spec::ViewImageToolOptions;
use crate::tools::handlers::view_image_spec::create_view_image_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

pub struct ViewImageHandler {
    options: ViewImageToolOptions,
}

impl Default for ViewImageHandler {
    fn default() -> Self {
        Self {
            options: ViewImageToolOptions {
                can_request_original_image_detail: false,
                unified_image_budget: false,
                environment_id_description: None,
            },
        }
    }
}

impl ViewImageHandler {
    pub(crate) fn new(options: ViewImageToolOptions) -> Self {
        Self { options }
    }
}

const VIEW_IMAGE_UNSUPPORTED_MESSAGE: &str =
    "view_image is not allowed because you do not support image inputs";
const VIEW_IMAGE_INVALID_MESSAGE: &str =
    "unable to process image: invalid or unsupported image data";

#[derive(Deserialize)]
struct ViewImageArgs {
    path: String,
    detail: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ViewImageDetail {
    High,
    Original,
}

impl ToolExecutor<ToolInvocation> for ViewImageHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("view_image")
    }

    fn spec(&self) -> ToolSpec {
        create_view_image_tool(self.options)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl ViewImageHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        if !invocation
            .step_context
            .settings
            .model_info
            .input_modalities
            .contains(&InputModality::Image)
        {
            return Err(FunctionCallError::RespondToModel(
                VIEW_IMAGE_UNSUPPORTED_MESSAGE.to_string(),
            ));
        }

        let ToolInvocation {
            environments,
            session,
            turn,
            step_context,
            payload,
            call_id,
            ..
        } = invocation;

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "view_image handler received unsupported payload".to_string(),
                ));
            }
        };

        let ViewImageArgs { path, detail } = parse_arguments(&arguments)?;
        // Keep accepting previously supported detail hints after they disappear from the schema.
        let detail = match detail.as_deref() {
            None => None,
            Some("high") => Some(ViewImageDetail::High),
            Some("original") => Some(ViewImageDetail::Original),
            Some(detail) => {
                return Err(FunctionCallError::RespondToModel(format!(
                    "view_image.detail only supports `high` or `original`; omit `detail` for default high resized behavior, got `{detail}`"
                )));
            }
        };

        let turn_environment = selected_executor(&environments, &step_context.environments)?;
        let path_uri = turn_environment.cwd().join(&path).map_err(|err| {
            FunctionCallError::RespondToModel(format!(
                "unable to resolve image path `{path}` against environment cwd `{}`: {err}",
                turn_environment.cwd(),
            ))
        })?;
        let model_visible_path = path_uri.inferred_native_path_string();
        let sandbox = turn_environment.sandbox_context(/*additional_permissions*/ None);
        let fs = turn_environment.environment().get_filesystem();

        let metadata = fs
            .get_metadata(&path_uri, GetMetadataOptions::default(), Some(&sandbox))
            .await
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "unable to locate image at `{model_visible_path}`: {error}"
                ))
            })?;

        if !metadata.is_file {
            return Err(FunctionCallError::RespondToModel(format!(
                "image path `{model_visible_path}` is not a file"
            )));
        }
        let mode = ImagePreparationMode::for_model(
            &turn.config.features,
            &step_context.settings.model_info,
        );
        let sanitize = mode.decoder == PromptImageDecoder::Sanitizer;
        let invalid_image =
            || FunctionCallError::RespondToModel(VIEW_IMAGE_INVALID_MESSAGE.to_string());
        if sanitize && metadata.size > MAX_SANITIZED_IMAGE_BYTES as u64 {
            return Err(invalid_image());
        }
        let file_bytes = fs
            .read_file(&path_uri, ReadFileOptions::default(), Some(&sandbox))
            .await
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "unable to read image at `{model_visible_path}`: {error}"
                ))
            })?;
        let can_request_original_detail =
            can_request_original_image_detail(&step_context.settings.model_info);
        let use_original_detail =
            can_request_original_detail && matches!(detail, Some(ViewImageDetail::Original));
        let image_detail = if use_original_detail {
            ImageDetail::Original
        } else {
            DEFAULT_IMAGE_DETAIL
        };
        let pre_bound_for_code_mode = image_detail != ImageDetail::Original
            && file_bytes.len() > MAX_BOUNDED_PROMPT_IMAGE_BYTES;

        // Validate before passing the image to Code Mode or history.
        if sanitize {
            if file_bytes.len() > MAX_SANITIZED_IMAGE_BYTES {
                return Err(invalid_image());
            }
        } else if !pre_bound_for_code_mode {
            image::load_from_memory(&file_bytes).map_err(|_| invalid_image())?;
        }

        // Return the original so history can resize it and report the change to the model.
        let image_url = data_url_from_bytes("application/octet-stream", &file_bytes);
        let prepared = if sanitize || pre_bound_for_code_mode {
            // Check the image now so view_image can report an error before returning it, and
            // pre-bound oversized non-original images before handing them to Code Mode so raw
            // multi-MB PNGs never cross the Code Mode runtime payload cap.
            resize_image(&image_url, &mut Some(image_detail), mode).map_err(|_| invalid_image())?
        } else {
            None
        };
        let code_mode_image_url = pre_bound_for_code_mode
            .then(|| prepared.map(PreparedInlineImage::into_data_url))
            .flatten();

        let item = TurnItem::ImageView(ImageViewItem {
            id: call_id.into(),
            path: path_uri,
        });
        session.emit_turn_item_started(turn.as_ref(), &item).await;
        session.emit_turn_item_completed(turn.as_ref(), item).await;

        Ok(boxed_tool_output(ViewImageOutput {
            image_url,
            code_mode_image_url,
            image_detail,
            unified_image_budget: self.options.unified_image_budget,
        }))
    }
}

impl CoreToolRuntime for ViewImageHandler {
    fn environments_for_input(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ToolEnvironments, FunctionCallError> {
        function_tool_environment(invocation, |args: ToolEnvironmentArgs| args.environment_id)
    }

    fn is_builtin_control_tool(&self) -> bool {
        true
    }
}

pub struct ViewImageOutput {
    image_url: String,
    code_mode_image_url: Option<String>,
    image_detail: ImageDetail,
    unified_image_budget: bool,
}

impl ToolOutput for ViewImageOutput {
    fn log_output(&self) -> String {
        format!("<image data URL omitted: {} bytes>", self.image_url.len())
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let body =
            FunctionCallOutputBody::ContentItems(vec![FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: self.image_url.clone(),
                },
                detail: Some(self.image_detail),
            }]);
        let output = FunctionCallOutputPayload {
            body,
            success: Some(true),
        };

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        let image_url = self
            .code_mode_image_url
            .as_deref()
            .unwrap_or(&self.image_url);
        let value = if self.unified_image_budget && self.image_detail != ImageDetail::Original {
            serde_json::json!({ "image_url": image_url })
        } else {
            serde_json::json!({
                "image_url": image_url,
                "detail": self.image_detail
            })
        };
        CodeModeToolResult::from(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PermissionProfileSnapshot;
    use crate::environment_selection::TurnEnvironmentState;
    use crate::session::step_context::StepContext;
    use crate::session::tests::make_session_and_context;
    use crate::session::turn_context::TurnEnvironment;
    use crate::tools::context::ToolCallSource;
    use crate::tools::context::ToolInvocation;
    use crate::turn_diff_tracker::TurnDiffTracker;
    use codex_protocol::models::PermissionProfile;
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemSandboxEntry;
    use codex_protocol::permissions::FileSystemSandboxPolicy;
    use codex_protocol::permissions::NetworkSandboxPolicy;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use codex_utils_path_uri::PathUri;
    use core_test_support::TempDirExt;
    use image::ImageBuffer;
    use image::ImageFormat;
    use image::Rgba;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::io::Cursor;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    fn replace_default_environment_cwd(turn: &mut crate::TurnContext, cwd: AbsolutePathBuf) {
        let mut current = turn
            .initial_environments
            .turn_environments()
            .next()
            .cloned()
            .expect("default local turn environment");
        current.config_mut().workspace_roots.clear();
        let mut selection = current.selection;
        selection.cwd = PathUri::from_abs_path(&cwd);
        selection.workspace_roots.clear();
        turn.initial_environments.environments[0] =
            TurnEnvironmentState::Ready(TurnEnvironment::from_attachment(
                selection,
                current.config_origin,
                current.attachment,
                current.shell,
            ));
    }

    fn tiny_png() -> Vec<u8> {
        let image = ImageBuffer::from_pixel(
            /*width*/ 1,
            /*height*/ 1,
            Rgba([255u8, 0, 0, 255]),
        );
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("encode test image");
        bytes
    }

    #[test]
    fn log_preview_omits_image_data() {
        let output = ViewImageOutput {
            image_url: "data:image/png;base64,AAA".to_string(),
            code_mode_image_url: None,
            image_detail: DEFAULT_IMAGE_DETAIL,
            unified_image_budget: false,
        };

        assert_eq!(output.log_output(), "<image data URL omitted: 25 bytes>");
    }

    #[test]
    fn code_mode_result_returns_image_url_object() {
        let output = ViewImageOutput {
            image_url: "data:image/png;base64,AAA".to_string(),
            code_mode_image_url: None,
            image_detail: DEFAULT_IMAGE_DETAIL,
            unified_image_budget: false,
        };

        let result = output
            .code_mode_result(&ToolPayload::Function {
                arguments: "{}".to_string(),
            })
            .into_json();

        assert_eq!(
            result,
            json!({
                "image_url": "data:image/png;base64,AAA",
                "detail": "high",
            })
        );
    }

    #[test]
    fn code_mode_result_unified_budget_omits_default_detail_and_preserves_original() {
        let payload = ToolPayload::Function {
            arguments: "{}".to_string(),
        };
        let default_output = ViewImageOutput {
            image_url: "data:application/octet-stream;base64,RAW".to_string(),
            code_mode_image_url: Some("data:image/jpeg;base64,BOUNDED".to_string()),
            image_detail: ImageDetail::High,
            unified_image_budget: true,
        };
        assert_eq!(
            default_output.code_mode_result(&payload).into_json(),
            json!({
                "image_url": "data:image/jpeg;base64,BOUNDED",
            })
        );

        let original_output = ViewImageOutput {
            image_url: "data:application/octet-stream;base64,RAW".to_string(),
            code_mode_image_url: None,
            image_detail: ImageDetail::Original,
            unified_image_budget: true,
        };
        assert_eq!(
            original_output.code_mode_result(&payload).into_json(),
            json!({
                "image_url": "data:application/octet-stream;base64,RAW",
                "detail": "original",
            })
        );
    }

    #[tokio::test]
    async fn handle_passes_sandbox_context_for_local_filesystem_reads() {
        let (session, mut turn) = make_session_and_context().await;
        let image_dir = tempfile::tempdir().expect("create image temp dir");
        let image_cwd = image_dir.abs();

        replace_default_environment_cwd(&mut turn, image_cwd.clone());
        let image_path = image_cwd.join("image.png");
        std::fs::write(image_path.as_path(), tiny_png()).expect("write test image");
        Arc::make_mut(&mut turn.config)
            .permissions
            .set_permission_profile(PermissionProfile::Disabled)
            .expect("set thread permission profile");
        let TurnEnvironmentState::Ready(environment) =
            &mut turn.initial_environments.environments[0]
        else {
            panic!("default environment should be ready");
        };
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::from_runtime_permissions(
                &FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
                    image_cwd.into(),
                    FileSystemAccessMode::Read,
                )]),
                NetworkSandboxPolicy::Restricted,
            ));
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::new(session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-image".into(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                native_call: None,
                environments: Default::default(),
                payload: ToolPayload::Function {
                    arguments: json!({ "path": "image.png" }).to_string(),
                },
            })
            .await;

        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("expected sandboxed filesystem error");
        };
        assert!(
            message.contains("sandboxed filesystem operations require configured runtime paths"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn handle_rejects_unsupported_detail() {
        let (session, turn) = make_session_and_context().await;
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::new(session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-image".into(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                native_call: None,
                environments: Default::default(),
                payload: ToolPayload::Function {
                    arguments: json!({ "path": "image.png", "detail": "low" }).to_string(),
                },
            })
            .await;

        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("expected unsupported detail error");
        };
        assert_eq!(
            message,
            "view_image.detail only supports `high` or `original`; omit `detail` for default high resized behavior, got `low`"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_accepts_explicit_high_detail() {
        let (session, mut turn) = make_session_and_context().await;
        let image_dir = tempfile::tempdir().expect("create image temp dir");
        let image_cwd = image_dir.abs();

        replace_default_environment_cwd(&mut turn, image_cwd.clone());
        let image_path = image_cwd.join("image.png");
        std::fs::write(image_path.as_path(), tiny_png()).expect("write test image");
        let TurnEnvironmentState::Ready(environment) =
            &mut turn.initial_environments.environments[0]
        else {
            panic!("default environment should be ready");
        };
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::new(session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-image".into(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::Direct,
                native_call: None,
                environments: Default::default(),
                payload: ToolPayload::Function {
                    arguments: json!({ "path": "image.png", "detail": "high" }).to_string(),
                },
            })
            .await;

        result.expect("explicit high detail should be accepted");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_rejects_invalid_image_before_returning_output_to_code_mode() {
        let (session, mut turn) = make_session_and_context().await;
        let image_dir = tempfile::tempdir().expect("create image temp dir");
        let image_cwd = image_dir.abs();

        replace_default_environment_cwd(&mut turn, image_cwd.clone());
        let image_path = image_cwd.join("not-an-image.txt");
        std::fs::write(image_path.as_path(), b"arbitrary file contents")
            .expect("write invalid image");
        let TurnEnvironmentState::Ready(environment) =
            &mut turn.initial_environments.environments[0]
        else {
            panic!("default environment should be ready");
        };
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
        let turn = Arc::new(turn);

        let result = ViewImageHandler::default()
            .handle(ToolInvocation {
                session: Arc::new(session),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                turn,
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-view-image".into(),
                tool_name: codex_tools::ToolName::plain("view_image"),
                source: ToolCallSource::CodeMode {
                    cell_id: "cell-1".to_string(),
                    runtime_tool_call_id: "tool-1".to_string(),
                },
                native_call: None,
                environments: Default::default(),
                payload: ToolPayload::Function {
                    arguments: json!({ "path": "not-an-image.txt" }).to_string(),
                },
            })
            .await;

        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("expected invalid image error");
        };
        assert_eq!(message, VIEW_IMAGE_INVALID_MESSAGE);
    }

    fn noisy_png(width: u32, height: u32) -> Vec<u8> {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let image = ImageBuffer::from_fn(width, height, |x, y| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407 ^ u64::from(x) ^ (u64::from(y) << 16));
            let r = (state >> 24) as u8;
            let g = (state >> 32) as u8;
            let b = (state >> 40) as u8;
            Rgba([r, g, b, 255])
        });
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("encode noisy PNG");
        bytes
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_unified_budget_defaults_to_high_and_bounds_large_png_unless_original() {
        let (session, mut turn) = make_session_and_context().await;
        let image_dir = tempfile::tempdir().expect("create image temp dir");
        let image_cwd = image_dir.abs();

        replace_default_environment_cwd(&mut turn, image_cwd.clone());
        let raw_png = noisy_png(/*width*/ 2048, /*height*/ 1536);
        assert!(
            raw_png.len() > 500_000,
            "expected large noisy PNG, got {} bytes",
            raw_png.len()
        );
        let image_path = image_cwd.join("noisy.png");
        std::fs::write(image_path.as_path(), &raw_png).expect("write noisy PNG");
        let TurnEnvironmentState::Ready(environment) =
            &mut turn.initial_environments.environments[0]
        else {
            panic!("default environment should be ready");
        };
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
        let mut settings = turn.initial_settings.as_ref().clone();
        Arc::make_mut(&mut settings.model_info).supports_image_detail_original = true;
        turn.initial_settings = Arc::new(settings);
        let turn = Arc::new(turn);
        let session = Arc::new(session);
        let step_context = StepContext::for_test(Arc::clone(&turn));

        let handler = ViewImageHandler::new(ViewImageToolOptions {
            can_request_original_image_detail: true,
            unified_image_budget: true,
            environment_id_description: None,
        });

        let invoke = |arguments: serde_json::Value| {
            let handler = &handler;
            let session = Arc::clone(&session);
            let turn = Arc::clone(&turn);
            let step_context = step_context.clone();
            async move {
                let payload = ToolPayload::Function {
                    arguments: arguments.to_string(),
                };
                let output = handler
                    .handle(ToolInvocation {
                        session,
                        step_context,
                        turn,
                        cancellation_token: tokio_util::sync::CancellationToken::new(),
                        tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                        call_id: "call-view-image".into(),
                        tool_name: codex_tools::ToolName::plain("view_image"),
                        source: ToolCallSource::Direct,
                        native_call: None,
                        environments: Default::default(),
                        payload: payload.clone(),
                    })
                    .await
                    .expect("view_image should succeed");
                let ResponseInputItem::FunctionCallOutput { output, .. } =
                    output.to_response_item("call-view-image", &payload)
                else {
                    panic!("expected function call output");
                };
                let [
                    FunctionCallOutputContentItem::InputImage {
                        image: ImageReference::Inline { image_url },
                        detail,
                    },
                ] = output.content_items().expect("content items")
                else {
                    panic!("expected inline input image");
                };
                (image_url.clone(), *detail)
            }
        };

        let (default_url, default_detail) = invoke(json!({ "path": "noisy.png" })).await;
        assert_eq!(default_detail, Some(ImageDetail::High));
        for decoder in [PromptImageDecoder::Legacy, PromptImageDecoder::Sanitizer] {
            let mut detail = default_detail;
            let mut mode = ImagePreparationMode::default();
            mode.unified_budget = true;
            mode.decoder = decoder;
            let prepared = resize_image(&default_url, &mut detail, mode)
                .expect("resize_image should succeed")
                .expect("inline image should be prepared");
            assert_eq!(detail, Some(ImageDetail::High));
            let data_url = prepared.into_data_url();
            assert!(
                data_url.starts_with("data:image/jpeg;base64,"),
                "expected JPEG output for oversized non-original PNG ({decoder:?})"
            );
            let envelope_json = serde_json::to_string(&json!({
                "type": "input_image",
                "image_url": data_url,
                "detail": "high",
            }))
            .expect("serialize envelope");
            assert!(
                envelope_json.len() <= 500_000,
                "expected envelope <= 500_000 bytes, got {} ({decoder:?})",
                envelope_json.len()
            );
        }

        let (original_url, original_detail) =
            invoke(json!({ "path": "noisy.png", "detail": "original" })).await;
        assert_eq!(original_detail, Some(ImageDetail::Original));
        for decoder in [PromptImageDecoder::Legacy, PromptImageDecoder::Sanitizer] {
            let mut detail = original_detail;
            let mut mode = ImagePreparationMode::default();
            mode.unified_budget = true;
            mode.decoder = decoder;
            let prepared = resize_image(&original_url, &mut detail, mode)
                .expect("resize_image should succeed for original detail")
                .expect("inline image should be prepared");
            assert_eq!(detail, Some(ImageDetail::Original));
            let data_url = prepared.into_data_url();
            assert!(
                data_url.starts_with("data:image/png;base64,"),
                "expected PNG preserved for explicit original detail ({decoder:?})"
            );
        }
    }
}
