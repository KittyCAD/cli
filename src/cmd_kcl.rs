use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use image::DynamicImage;
use image::ImageReader;
use kcl_lib::TypedPath;
use kcl_lib::unit_conversion::ToKcmc;
use kcmc::format::Export3dFormat;
use kcmc::format::KclExportFormat;
use kcmc::format::OutputFormat3d as OutputFormat;
use kcmc::format::SldprtExportOptions;
use kcmc::ok_response::OkModelingCmdResponse;
use kittycad_modeling_cmds::units::UnitLength;
use kittycad_modeling_cmds::websocket::ModelingSessionData;
use kittycad_modeling_cmds::{self as kcmc};
use url::Url;

use crate::build_kcl_project::build_native_export_project;
use crate::iostreams::IoStreams;
use crate::kcl_error_fmt;
use crate::types::CameraStyle;
use crate::types::CameraView;
use crate::types::FormatOutput;

mod camera_angles;

/// Perform actions on `kcl` files.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKcl {
    #[clap(subcommand)]
    subcmd: SubCommand,
}

#[derive(clap::Args, Debug, Clone, Copy, Default)]
struct KclRunOptions {
    /// When there are KCL problems that are are errors, continue anyway.
    /// Problems (AKA compilation issues) may be detected in KCL parsing or
    /// execution and can have varying severity. Some errors are fatal and are
    /// not affected by this option. Which errors are considered fatal may
    /// change without notice.
    #[clap(long = "allow-errors", default_value = "false")]
    allow_errors: bool,
}

impl KclRunOptions {
    fn issue_check(self) -> kcl_error_fmt::KclIssueCheck {
        kcl_error_fmt::KclIssueCheck::from_allow_errors(self.allow_errors)
    }
}

#[derive(Parser, Debug, Clone)]
enum SubCommand {
    Export(CmdKclExport),
    #[clap(alias = "fmt")]
    Format(CmdKclFormat),
    Snapshot(CmdKclSnapshot),
    View(CmdKclView),
    Analyze(CmdKclAnalyze),
    Volume(CmdKclVolume),
    Mass(CmdKclMass),
    CenterOfMass(CmdKclCenterOfMass),
    Density(CmdKclDensity),
    SurfaceArea(CmdKclSurfaceArea),
    Lint(CmdKclLint),
    BoundingBox(CmdKclBoundingBox),
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKcl {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        match &self.subcmd {
            SubCommand::Export(cmd) => cmd.run(ctx).await,
            SubCommand::Format(cmd) => cmd.run(ctx).await,
            SubCommand::Snapshot(cmd) => cmd.run(ctx).await,
            SubCommand::View(cmd) => cmd.run(ctx).await,
            SubCommand::Analyze(cmd) => cmd.run(ctx).await,
            SubCommand::Volume(cmd) => cmd.run(ctx).await,
            SubCommand::Mass(cmd) => cmd.run(ctx).await,
            SubCommand::CenterOfMass(cmd) => cmd.run(ctx).await,
            SubCommand::Density(cmd) => cmd.run(ctx).await,
            SubCommand::SurfaceArea(cmd) => cmd.run(ctx).await,
            SubCommand::Lint(cmd) => cmd.run(ctx).await,
            SubCommand::BoundingBox(cmd) => cmd.run(ctx).await,
        }
    }
}

/// Export a `kcl` file as any other supported CAD file format.
///
/// ```shell
/// # convert kcl to obj
/// zoo kcl export --output-format=obj my-file.kcl output_dir
/// ```
///
/// ```shell
/// # convert kcl to step
/// zoo kcl export --output-format=step my-obj.kcl .
/// ```
///    
/// ```shell
/// # pass a file to convert from stdin
/// cat my-obj.kcl | zoo kcl export --output-format=step - output_dir
/// ```
///
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclExport {
    /// The path to the input kcl file to export.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// The path to a directory to output the files.
    #[clap(name = "output-dir", required = true)]
    pub output_dir: std::path::PathBuf,

    /// A valid output file format.
    #[clap(short = 't', long = "output-format", value_enum)]
    output_format: KclOutputFormat,

    /// If true, print a link to this request's tracing data.
    #[clap(long, default_value = "false")]
    pub show_trace: bool,

    /// If true, the output file should be deterministic, meaning any date or time information
    /// will be replaced with a fixed value.
    /// This is useful for when pushing to version control.
    #[clap(long, default_value = "false")]
    pub deterministic: bool,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum KclOutputFormat {
    Fbx,
    Glb,
    Gltf,
    Obj,
    Ply,
    Step,
    Stl,
    /// Native SolidWorks part.
    Sldprt,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclExport {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        // Make sure the output dir is a directory.
        if !self.output_dir.is_dir() {
            anyhow::bail!(
                "output directory `{}` does not exist or is not a directory",
                self.output_dir.to_str().unwrap_or("")
            );
        }

        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let settings = get_modeling_settings_from_project_toml(&filepath)?;

        let program = kcl_lib::Program::parse_no_errs(&code)
            .map_err(|err| kcl_error_fmt::into_miette_for_parse(&filepath.display().to_string(), &code, err))?;
        let meta_settings = program.meta_settings()?.unwrap_or_default();
        let units: UnitLength = meta_settings.default_length_units.to_kcmc();
        let output_format = get_output_format(self.output_format, units, self.deterministic);

        let (files, session_data) = match output_format {
            Export3dFormat::Kcl(_) => {
                if self.deterministic {
                    anyhow::bail!("--deterministic is unavailable for SolidWorks exports");
                }
                let project = build_native_export_project(&filepath, program)?;
                let cmd = kcmc::ModelingCmd::Export3d(
                    kcmc::Export3d::builder()
                        .format(output_format)
                        .kcl_source(project)
                        .build(),
                );
                let (response, session_data) = ctx.run_server_modeling_cmd("", cmd, settings).await?;
                let kcmc::websocket::OkWebSocketResponseData::Export { files } = response else {
                    anyhow::bail!("Expected a SolidWorks export response");
                };
                (files, session_data)
            }
            Export3dFormat::Scene(format) if crate::context::Context::use_server_kcl_execution() => {
                let (mut responses, session_data) = ctx
                    .run_server_kcl_then_modeling_cmds(
                        "",
                        &filepath,
                        &code,
                        vec![kcmc::ModelingCmd::Export(
                            kcmc::Export::builder().entity_ids(vec![]).format(format).build(),
                        )],
                        settings,
                        self.run_options.issue_check(),
                    )
                    .await?;
                let Some(kcmc::websocket::OkWebSocketResponseData::Export { files }) = responses.pop() else {
                    anyhow::bail!("Expected Export response from engine");
                };

                (files, session_data)
            }
            Export3dFormat::Scene(format) => {
                ctx.run_kcl_then_export(
                    &filepath.display().to_string(),
                    &code,
                    &program,
                    settings,
                    self.run_options.issue_check(),
                    format,
                )
                .await?
            }
            _ => anyhow::bail!("Unsupported export format"),
        };

        // Save the files to our export directory.
        for file in files {
            let path = self.output_dir.join(file.name);
            std::fs::write(&path, file.contents)?;

            writeln!(ctx.io.out, "Wrote file: {}", path.display())?;
        }

        if self.show_trace {
            print_trace_link(&mut ctx.io, &session_data)
        }

        Ok(())
    }
}

/// Format a `kcl` file.
///
/// ```shell
/// # Output to stdout by default
/// zoo kcl fmt my-file.kcl
/// ```
///
/// ```shell
/// # Overwrite the file
/// zoo kcl fmt -w my-file.kcl
/// ```
///
/// ```shell
/// # Pass a file to format from stdin
/// cat my-obj.kcl | zoo kcl fmt -
/// ```
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclFormat {
    /// The path to the input kcl file to format.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Write the output back to the original file.
    /// This will fail if the input is from stdin.
    #[clap(short, long)]
    pub write: bool,

    /// Size of a tab in spaces.
    #[clap(long, short, default_value = "2")]
    pub tab_size: usize,

    /// Prefer tabs over spaces.
    #[clap(long, default_value = "false")]
    pub use_tabs: bool,

    /// How to handle the final newline in the file. If true, ensure file ends with a newline. If false, ensure file does not end with a newline.
    #[clap(long, default_value = "true")]
    pub insert_final_newline: bool,

    /// Command output format.
    #[clap(long, short, value_enum)]
    pub format: Option<FormatOutput>,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclFormat {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        let options = kcl_lib::FormatOptions {
            tab_size: self.tab_size,
            use_tabs: self.use_tabs,
            insert_final_newline: self.insert_final_newline,
        };

        // Check if input is a directory.
        if self.input.is_dir() && self.write {
            // Recurisvely format all files in the directory.
            kcl_lib::recast_dir(&self.input, &options).await?;

            writeln!(ctx.io.out, "Formatted directory `{}`", self.input.display())?;

            // return early if we are not writing to a file.
            return Ok(());
        }

        let (code, _) = ctx.get_code_and_file_path(&self.input).await?;

        // Parse the file.
        let program = kcl_lib::Program::parse_no_errs(&code)?;

        // Recast the program to a string.
        let formatted = program.recast_with_options(&options);

        if self.write {
            if self.input.to_str().unwrap_or("-") == "-" {
                anyhow::bail!("cannot write to stdin");
            }

            // Write the formatted file back to the original file.
            std::fs::write(&self.input, formatted)?;
        } else if let Some(format) = &self.format {
            if format == &FormatOutput::Json {
                // Print the formatted file to stdout as json.
                writeln!(ctx.io.out, "{}", serde_json::to_string_pretty(&program)?)?;
            } else {
                anyhow::bail!("the `{format}` output format is not supported for `zoo kcl format`");
            }
        } else {
            // Print the formatted file to stdout.
            writeln!(ctx.io.out, "{formatted}")?;
        }

        Ok(())
    }
}

/// Snapshot a render of a `kcl` file as any supported image format.
///
/// ```shell
/// # snapshot as png
/// zoo kcl snapshot my-file.kcl my-file.png --angle iso
/// ```
///
/// ```shell
/// # pass a file to snapshot from stdin
/// cat my-obj.kcl | zoo kcl snapshot --output-format=png - my-file.png --angle iso
/// ```
///
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclSnapshot {
    /// The path to the input kcl file to snapshot.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// The path to a file to output the image.
    #[clap(name = "output-file", required = true)]
    pub output_file: std::path::PathBuf,

    /// A valid output image format.
    #[clap(short = 't', long = "output-format", value_enum)]
    output_format: Option<kittycad::types::ImageFormat>,

    /// If given, this command will reuse an existing KittyCAD modeling session.
    /// You can start the session via `zoo start-session 0.0.0.0:3333` in this CLI.
    /// Sessions return PNG using the server's fixed rendering settings.
    #[clap(long, conflicts_with_all = ["angle", "camera_style", "camera_padding", "replay", "allow_errors", "show_trace"])]
    pub session: Option<SocketAddr>,

    /// If true, print a link to this request's tracing data.
    #[clap(long, default_value = "false")]
    pub show_trace: bool,

    /// If true, tell engine to store a replay.
    #[clap(long, default_value = "false")]
    pub replay: bool,

    #[clap(flatten)]
    run_options: KclRunOptions,

    /// Which angle to take the snapshot from.
    /// Defaults to "front".
    #[clap(long, value_enum)]
    pub angle: Option<CameraView>,

    /// Which style of camera to use for snapshots.
    #[clap(long, value_enum, default_value_t)]
    pub camera_style: CameraStyle,

    /// How much padding to use when zooming before the screenshot.
    /// Positive padding will zoom out, negative padding will zoom in (and therefore crop).
    /// e.g. padding = 0.2 means the view will span 120% of the object(s) bounding box,
    /// and padding = -0.2 means the view will span 80% of the object(s) bounding box.
    ///
    /// To measure the silhouette's pixel offsets in a PNG with a transparent background, count fully transparent
    /// columns from the left (X) and rows from the bottom (Y), even when padding is zero.
    #[clap(long, default_value = "0.1", allow_negative_numbers = true)]
    pub camera_padding: f32,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclSnapshot {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        // Make sure the parent directory is a directory and exists.
        if let Some(parent) = self.output_file.parent()
            && !parent.is_dir()
            && !parent.to_str().unwrap_or("").is_empty()
        {
            anyhow::bail!(
                "directory `{}` does not exist or is not a directory",
                parent.to_str().unwrap_or("")
            );
        }

        // Parse the image format.
        let output_format = if let Some(output_format) = &self.output_format {
            match output_format {
                kittycad::types::ImageFormat::Png => kcmc::ImageFormat::Png,
                kittycad::types::ImageFormat::Jpeg => kcmc::ImageFormat::Jpeg,
            }
        } else {
            get_image_format_from_extension_kcmc(&crate::cmd_file::get_extension(self.output_file.clone()))?
        };

        if self.session.is_some() && output_format != kcmc::ImageFormat::Png {
            anyhow::bail!(
                "--session only supports PNG snapshots; use --output-format png or omit --session for other formats"
            );
        }

        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let mut executor_settings = get_modeling_settings_from_project_toml(&filepath)?;
        executor_settings.with_replay(self.replay.then_some(filepath.to_string_lossy().to_string()));
        // Required for transparent solids (e.g. with `appearance(opacity = 40)`).
        executor_settings.with_ssao();

        let (many_pngs, session_data) = match self.session {
            Some(addr) => {
                let client = reqwest::ClientBuilder::new().build()?;
                let url = Url::parse(&format!("http://{addr}"))?;
                let resp = client
                    .post(url)
                    .body(serde_json::to_vec(&kcl_lib::test_server::RequestBody {
                        kcl_program: code,
                        test_name: self.input.display().to_string(),
                    })?)
                    .send()
                    .await?;
                let status = resp.status();
                if status.is_success() {
                    (vec![resp.bytes().await?.to_vec()], Default::default())
                } else {
                    let err_msg = resp.text().await?;
                    anyhow::bail!("{status}: {err_msg}")
                }
            }
            None => match self.angle.unwrap_or_default() {
                CameraView::Front => {
                    let (responses, session_data) = ctx
                        .run_kcl_then_snapshots(
                            "",
                            &filepath.display().to_string(),
                            &code,
                            one_sided_view(
                                camera_angles::front(),
                                self.camera_style,
                                self.camera_padding,
                                output_format,
                            ),
                            executor_settings,
                            self.run_options.issue_check(),
                        )
                        .await?;
                    (
                        responses.into_iter().map(|resp| resp.contents.0).collect(),
                        session_data,
                    )
                }
                CameraView::Top => {
                    let (responses, session_data) = ctx
                        .run_kcl_then_snapshots(
                            "",
                            &filepath.display().to_string(),
                            &code,
                            one_sided_view(
                                camera_angles::top(),
                                self.camera_style,
                                self.camera_padding,
                                output_format,
                            ),
                            executor_settings,
                            self.run_options.issue_check(),
                        )
                        .await?;
                    (
                        responses.into_iter().map(|resp| resp.contents.0).collect(),
                        session_data,
                    )
                }
                CameraView::RightSide => {
                    let (responses, session_data) = ctx
                        .run_kcl_then_snapshots(
                            "",
                            &filepath.display().to_string(),
                            &code,
                            one_sided_view(
                                camera_angles::right_side(),
                                self.camera_style,
                                self.camera_padding,
                                output_format,
                            ),
                            executor_settings,
                            self.run_options.issue_check(),
                        )
                        .await?;
                    (
                        responses.into_iter().map(|resp| resp.contents.0).collect(),
                        session_data,
                    )
                }
                CameraView::Iso => {
                    let (responses, session_data) = ctx
                        .run_kcl_then_snapshots(
                            "",
                            &filepath.display().to_string(),
                            &code,
                            one_sided_view(
                                camera_angles::iso(),
                                self.camera_style,
                                self.camera_padding,
                                output_format,
                            ),
                            executor_settings,
                            self.run_options.issue_check(),
                        )
                        .await?;
                    (
                        responses.into_iter().map(|resp| resp.contents.0).collect(),
                        session_data,
                    )
                }
                CameraView::FourWays => {
                    let (responses, session_data) = ctx
                        .run_kcl_then_snapshots(
                            "",
                            &filepath.display().to_string(),
                            &code,
                            four_sides_view(self.camera_style, self.camera_padding, output_format),
                            executor_settings,
                            self.run_options.issue_check(),
                        )
                        .await?;
                    (
                        responses.into_iter().map(|resp| resp.contents.0).collect(),
                        session_data,
                    )
                }
            },
        };
        let output_file_display = self.output_file.display().to_string();

        let from_engine = if crate::context::Context::use_server_kcl_execution() {
            "from engine "
        } else {
            ""
        };

        // Is there just 1 PNG?
        match <[_; 1]>::try_from(many_pngs) {
            Ok([single]) => {
                std::fs::write(&self.output_file, single)?;
                writeln!(ctx.io.out, "Snapshot {from_engine}saved to `{output_file_display}`")?;
            }
            // If not, maybe there's 4 PNGs?
            Err(output_file_contents) => match <[_; 4]>::try_from(output_file_contents) {
                Ok([a, b, c, d]) => {
                    let [a, b, c, d] = match output_format {
                        kcmc::ImageFormat::Png => four_readers(a, b, c, d, image::ImageFormat::Png),
                        kcmc::ImageFormat::Jpeg => four_readers(a, b, c, d, image::ImageFormat::Jpeg),
                        other => {
                            anyhow::bail!("Unknown image response {other:?}");
                        }
                    };
                    combine_quadrants(
                        &a.decode()?,
                        &b.decode()?,
                        &c.decode()?,
                        &d.decode()?,
                        &self.output_file,
                        output_format,
                    )?;
                    writeln!(ctx.io.out, "Snapshot {from_engine}saved to `{output_file_display}`")?;
                }
                // If not 4, error.
                Err(vec) => {
                    anyhow::bail!("Can only handle 1 or 4 images but received {}", vec.len());
                }
            },
        };

        if self.show_trace {
            print_trace_link(&mut ctx.io, &session_data)
        }

        Ok(())
    }
}

fn four_readers(
    a: Vec<u8>,
    b: Vec<u8>,
    c: Vec<u8>,
    d: Vec<u8>,
    fmt: image::ImageFormat,
) -> [ImageReader<std::io::Cursor<Vec<u8>>>; 4] {
    use std::io::Cursor;
    let mut a = ImageReader::new(Cursor::new(a));
    a.set_format(fmt);
    let mut b = ImageReader::new(Cursor::new(b));
    b.set_format(fmt);
    let mut c = ImageReader::new(Cursor::new(c));
    c.set_format(fmt);
    let mut d = ImageReader::new(Cursor::new(d));
    d.set_format(fmt);
    [a, b, c, d]
}

/// View a render of a `kcl` file in your terminal.
///
/// ```shell
/// zoo kcl view my-file.kcl --angle iso
/// ```
///
/// ```shell
/// # pass a file to view from stdin
/// cat my-obj.kcl | zoo kcl view - --angle iso
/// ```
///
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclView {
    /// The path to the input kcl file to view.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Which angle to take the snapshot from.
    /// Defaults to "front".
    #[clap(long, value_enum)]
    pub angle: Option<CameraView>,

    /// Which style of camera to use for snapshots.
    #[clap(long, value_enum, default_value_t)]
    pub camera_style: CameraStyle,

    /// How much padding to use when zooming before the screenshot.
    /// Positive padding will zoom out, negative padding will zoom in (and therefore crop).
    /// e.g. padding = 0.2 means the view will span 120% of the object(s) bounding box,
    /// and padding = -0.2 means the view will span 80% of the object(s) bounding box.
    #[clap(long, default_value = "0.1", allow_negative_numbers = true)]
    pub camera_padding: f32,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclView {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let executor_settings = get_modeling_settings_from_project_toml(&filepath)?;

        // Create a temporary file to write the snapshot to.
        let mut tmp_file = std::env::temp_dir();
        tmp_file.push(format!("zoo-kcl-view-{}.png", uuid::Uuid::new_v4()));

        let output_format = kcmc::ImageFormat::Png;
        match self.angle.unwrap_or_default() {
            CameraView::Front => {
                self.write_single_image(
                    camera_angles::front(),
                    ctx,
                    code,
                    &filepath,
                    output_format,
                    &tmp_file,
                    executor_settings,
                )
                .await?;
            }
            CameraView::Top => {
                self.write_single_image(
                    camera_angles::top(),
                    ctx,
                    code,
                    &filepath,
                    output_format,
                    &tmp_file,
                    executor_settings,
                )
                .await?;
            }
            CameraView::RightSide => {
                self.write_single_image(
                    camera_angles::right_side(),
                    ctx,
                    code,
                    &filepath,
                    output_format,
                    &tmp_file,
                    executor_settings,
                )
                .await?;
            }
            CameraView::Iso => {
                self.write_single_image(
                    camera_angles::iso(),
                    ctx,
                    code,
                    &filepath,
                    output_format,
                    &tmp_file,
                    executor_settings,
                )
                .await?;
            }
            CameraView::FourWays => {
                let (responses, _session_data) = ctx
                    .run_kcl_then_snapshots(
                        "",
                        &filepath.display().to_string(),
                        &code,
                        four_sides_view(self.camera_style, self.camera_padding, output_format),
                        executor_settings,
                        self.run_options.issue_check(),
                    )
                    .await?;
                let [a, b, c, d] = responses
                    .into_iter()
                    .map(|resp| resp.contents.0)
                    .collect::<Vec<_>>()
                    .try_into()
                    .map_err(|snaps: Vec<_>| {
                        anyhow::anyhow!("Expected 4 images from the 4-way view, but only found {}", snaps.len())
                    })?;
                let [a, b, c, d] = four_readers(a, b, c, d, image::ImageFormat::Png);
                combine_quadrants(
                    &a.decode()?,
                    &b.decode()?,
                    &c.decode()?,
                    &d.decode()?,
                    &tmp_file,
                    output_format,
                )?;
            }
        };

        let (width, height) = (ctx.io.tty_size)()?;

        let offset_x = 0;
        let offset_y = 0;
        // Now we setup the terminal viewer.
        let image_conf = viuer::Config {
            // set offset
            x: offset_x,
            y: offset_y,
            // set dimensions
            width: Some(width as u32 - (offset_x * 2) as u32),
            // Make sure to leave the last row at the bottom for the prompt.
            // Which is what the +1 is.
            height: Some(height as u32 - ((offset_y * 2) + 1) as u32),
            ..Default::default()
        };
        viuer::print_from_file(&tmp_file, &image_conf)?;

        // Remove the temporary file.
        std::fs::remove_file(&tmp_file)?;

        Ok(())
    }
}

impl CmdKclView {
    #[allow(clippy::too_many_arguments)]
    async fn write_single_image(
        &self,
        angle: kcmc::ModelingCmd,
        ctx: &mut crate::context::Context<'_>,
        code: String,
        filepath: &Path,
        output_format: kcmc::ImageFormat,
        tmp_file: &Path,
        executor_settings: CliExecutorSettings,
    ) -> Result<()> {
        let (responses, _session_data) = ctx
            .run_kcl_then_snapshots(
                "",
                &filepath.display().to_string(),
                &code,
                one_sided_view(angle, self.camera_style, self.camera_padding, output_format),
                executor_settings,
                self.run_options.issue_check(),
            )
            .await?;
        let num_responses = responses.len();
        use kcmc::output as mout;
        let Ok([response]) = <Vec<mout::TakeSnapshot> as TryInto<[mout::TakeSnapshot; 1]>>::try_into(responses) else {
            anyhow::bail!("Expected 1 response but got {}", num_responses);
        };
        let png_bytes = response.contents.0;
        // Save the snapshot locally.
        std::fs::write(tmp_file, &png_bytes)?;
        Ok(())
    }
}

/// Get the  image format from the extension.
pub fn get_image_format_from_extension_kcmc(ext: &str) -> Result<kcmc::ImageFormat> {
    match kittycad_modeling_cmds::ImageFormat::from_str(ext) {
        Ok(format) => Ok(format),
        Err(_) => {
            anyhow::bail!(
                "unknown source format for file extension: {ext}. Try setting the `--src-format` flag explicitly or use a valid format."
            )
        }
    }
}

/// Get the  image format from the extension.
pub fn get_image_format_from_extension_dot_rs(ext: &str) -> Result<kittycad::types::ImageFormat> {
    match kittycad::types::ImageFormat::from_str(ext) {
        Ok(format) => Ok(format),
        Err(_) => {
            anyhow::bail!(
                "unknown source format for file extension: {ext}. Try setting the `--src-format` flag explicitly or use a valid format."
            )
        }
    }
}

fn get_output_format(
    format: KclOutputFormat,
    src_unit: kittycad_modeling_cmds::units::UnitLength,
    deterministic: bool,
) -> Export3dFormat {
    // Zoo co-ordinate system.
    //
    // * Forward: -Y
    // * Up: +Z
    // * Handedness: Right
    let coords = kcmc::coord::System {
        forward: kcmc::coord::AxisDirectionPair {
            axis: kcmc::coord::Axis::Y,
            direction: kcmc::coord::Direction::Negative,
        },
        up: kcmc::coord::AxisDirectionPair {
            axis: kcmc::coord::Axis::Z,
            direction: kcmc::coord::Direction::Positive,
        },
    };

    let format = match format {
        KclOutputFormat::Fbx => OutputFormat::Fbx(
            kcmc::format::fbx::export::Options::builder()
                .storage(kcmc::format::fbx::export::Storage::Binary)
                .maybe_created(if deterministic {
                    Some("1970-01-01T00:00:00Z".parse().unwrap())
                } else {
                    None
                })
                .build(),
        ),
        KclOutputFormat::Glb => OutputFormat::Gltf(
            kcmc::format::gltf::export::Options::builder()
                .storage(kcmc::format::gltf::export::Storage::Binary)
                .presentation(kcmc::format::gltf::export::Presentation::Compact)
                .build(),
        ),
        KclOutputFormat::Gltf => OutputFormat::Gltf(
            kcmc::format::gltf::export::Options::builder()
                .storage(kcmc::format::gltf::export::Storage::Embedded)
                .presentation(kcmc::format::gltf::export::Presentation::Pretty)
                .build(),
        ),
        KclOutputFormat::Obj => OutputFormat::Obj(
            kcmc::format::obj::export::Options::builder()
                .coords(coords)
                .units(src_unit)
                .build(),
        ),
        KclOutputFormat::Ply => OutputFormat::Ply(
            kcmc::format::ply::export::Options::builder()
                .storage(kcmc::format::ply::export::Storage::Ascii)
                .coords(coords)
                .selection(kcmc::format::Selection::DefaultScene)
                .units(src_unit)
                .build(),
        ),
        KclOutputFormat::Step => OutputFormat::Step(
            kcmc::format::step::export::Options::builder()
                .coords(coords)
                .maybe_created(if deterministic {
                    Some("1970-01-01T00:00:00Z".parse().unwrap())
                } else {
                    None
                })
                .build(),
        ),
        KclOutputFormat::Stl => OutputFormat::Stl(
            kcmc::format::stl::export::Options::builder()
                .storage(kcmc::format::stl::export::Storage::Ascii)
                .coords(coords)
                .units(src_unit)
                .selection(kcmc::format::Selection::DefaultScene)
                .build(),
        ),
        KclOutputFormat::Sldprt => {
            return Export3dFormat::Kcl(KclExportFormat::Sldprt(SldprtExportOptions {
                default_length_unit: Some(src_unit),
            }));
        }
    };
    format.into()
}

#[derive(Debug, Clone, serde::Serialize)]
struct KclAnalyzeOutput {
    volume: kcmc::output::Volume,
    mass: kcmc::output::Mass,
    density: KclAnalyzeDensityOutput,
    surface_area: kcmc::output::SurfaceArea,
    center_of_mass: kcmc::output::CenterOfMass,
    bounding_box: kcmc::output::BoundingBox,
}

#[derive(Debug, Clone, serde::Serialize)]
struct KclAnalyzeDensityOutput {
    density: f64,
    output_unit: kcmc::units::UnitDensity,
}

#[derive(Debug, Clone, serde::Serialize, tabled::Tabled)]
struct KclAnalyzeTableRow {
    property: String,
    value: String,
    unit: String,
}

impl KclAnalyzeOutput {
    fn table_rows(&self) -> Vec<KclAnalyzeTableRow> {
        vec![
            KclAnalyzeTableRow {
                property: "volume".to_string(),
                value: self.volume.volume.to_string(),
                unit: self.volume.output_unit.to_string(),
            },
            KclAnalyzeTableRow {
                property: "mass".to_string(),
                value: self.mass.mass.to_string(),
                unit: self.mass.output_unit.to_string(),
            },
            KclAnalyzeTableRow {
                property: "density".to_string(),
                value: self.density.density.to_string(),
                unit: self.density.output_unit.to_string(),
            },
            KclAnalyzeTableRow {
                property: "surface_area".to_string(),
                value: self.surface_area.surface_area.to_string(),
                unit: self.surface_area.output_unit.to_string(),
            },
            KclAnalyzeTableRow {
                property: "center_of_mass".to_string(),
                value: format!(
                    "({}, {}, {})",
                    self.center_of_mass.center_of_mass.x,
                    self.center_of_mass.center_of_mass.y,
                    self.center_of_mass.center_of_mass.z
                ),
                unit: self.center_of_mass.output_unit.to_string(),
            },
            KclAnalyzeTableRow {
                property: "bounding_box_center".to_string(),
                value: format!(
                    "({}, {}, {})",
                    self.bounding_box.center.x, self.bounding_box.center.y, self.bounding_box.center.z
                ),
                unit: self.center_of_mass.output_unit.to_string(),
            },
            KclAnalyzeTableRow {
                property: "bounding_box_dimensions".to_string(),
                value: format!(
                    "({}, {}, {})",
                    self.bounding_box.dimensions.x, self.bounding_box.dimensions.y, self.bounding_box.dimensions.z
                ),
                unit: self.center_of_mass.output_unit.to_string(),
            },
        ]
    }
}

/// Analyze multiple physical properties of objects in a kcl file.
///
/// This runs KCL once and then returns all requested analyses from the same scene.
///
/// ```shell
/// # analyze a file and print a table
/// zoo kcl analyze my-file.kcl --material-density 1.0 --material-density-unit lb-ft3
/// ```
///
/// ```shell
/// # output for scripting
/// zoo kcl analyze my-file.kcl --format json --material-density 1.0 --material-density-unit lb-ft3
/// ```
///
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclAnalyze {
    /// The path to the input file.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// How dense is the material?
    #[clap(long = "material-density", default_value_t = 1.0)]
    material_density: f32,

    /// What units are `material-density` measured in?
    #[clap(long = "material-density-unit", value_enum, default_value = "kg:m3")]
    material_density_unit: kcmc::units::UnitDensity,

    /// How to present the data to stdout. Machine-friendly and human-friendly options.
    #[clap(long, value_enum)]
    pub format: Option<FormatOutput>,

    /// What units do you want volumes shown in?
    #[clap(long = "volume-output-unit", value_enum, default_value = "m3")]
    pub volume_output_unit: kcmc::units::UnitVolume,

    /// What units do you want masses shown in?
    #[clap(long = "mass-output-unit", value_enum, default_value = "kg")]
    pub mass_output_unit: kcmc::units::UnitMass,

    /// What units do you want densities shown in?
    #[clap(long = "density-output-unit", value_enum, default_value = "kg:m3")]
    pub density_output_unit: kcmc::units::UnitDensity,

    /// What units do you want areas shown in?
    #[clap(long = "surface-area-output-unit", value_enum, default_value = "m2")]
    pub surface_area_output_unit: kcmc::units::UnitArea,

    /// What units do you want lengths shown in?
    #[clap(long = "center-of-mass-output-unit", value_enum, default_value = "m")]
    pub center_of_mass_output_unit: kcmc::units::UnitLength,

    /// If true, print a link to this request's tracing data.
    #[clap(long, default_value = "false")]
    pub show_trace: bool,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclAnalyze {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        if self.material_density == 0.0 {
            anyhow::bail!("`--material-density` must not be 0.0");
        }

        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let executor_settings = get_modeling_settings_from_project_toml(&filepath)?;

        let (responses, session_data) = ctx
            .run_kcl_then_modeling_cmds(
                "",
                &filepath.display().to_string(),
                &code,
                vec![kcmc::ModelingCmd::PhysicalProperties(
                    kcmc::PhysicalProperties::builder()
                        .material_density(self.material_density.into())
                        .material_density_unit(self.material_density_unit)
                        // Analyze reports the supplied density, converted below. The engine's
                        // independent density calculation still requires a material mass.
                        .material_mass(1.0)
                        .material_mass_unit(kcmc::units::UnitMass::Kilograms)
                        .mass_output_unit(self.mass_output_unit)
                        .density_output_unit(self.density_output_unit)
                        .volume_output_unit(self.volume_output_unit)
                        .surface_area_output_unit(self.surface_area_output_unit)
                        .center_of_mass_output_unit(self.center_of_mass_output_unit)
                        .bounding_box_output_unit(self.center_of_mass_output_unit)
                        .build(),
                )],
                executor_settings,
                self.run_options.issue_check(),
            )
            .await?;

        use kcmc::websocket::OkWebSocketResponseData::Modeling;
        let properties = match responses.into_iter().next() {
            Some(Modeling {
                modeling_response: OkModelingCmdResponse::PhysicalProperties(data),
            }) => data,
            Some(resp) => anyhow::bail!("Unexpected response from engine: {resp:?}"),
            None => anyhow::bail!("Expected physical properties response from engine"),
        };

        let density_value = self
            .material_density_unit
            .convert_to(self.density_output_unit, self.material_density.into());
        let density = KclAnalyzeDensityOutput {
            density: density_value,
            output_unit: self.density_output_unit,
        };

        let output = KclAnalyzeOutput {
            volume: properties.volume,
            mass: properties.mass,
            density,
            surface_area: properties.surface_area,
            center_of_mass: properties.center_of_mass,
            bounding_box: properties.bounding_box,
        };

        let format = ctx.format(&self.format)?;
        match format {
            FormatOutput::Json => ctx.io.write_output_json(&serde_json::to_value(&output)?)?,
            FormatOutput::Yaml => ctx.io.write_output_yaml(&output)?,
            FormatOutput::Table => ctx.io.write_output_for_vec(&format, output.table_rows())?,
        }

        if self.show_trace {
            print_trace_link(&mut ctx.io, &session_data)
        }
        Ok(())
    }
}

/// Get the volume of an object in a kcl file.
///
/// ```shell
/// # get the volume of a file
/// zoo kcl volume my-file.kcl --output-unit mm3
/// ```
///
/// ```shell
/// # pass a file from stdin
/// cat my-file.kcl | zoo kcl volume - --output-unit m3
/// ```
///     
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclVolume {
    /// The path to the input file.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Output format.
    #[clap(long, short, value_enum)]
    pub format: Option<FormatOutput>,

    /// Output unit.
    #[clap(long = "output-unit", short = 'u', value_enum)]
    pub output_unit: kcmc::units::UnitVolume,

    /// If true, print a link to this request's tracing data.
    #[clap(long, default_value = "false")]
    pub show_trace: bool,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

/// Get the bounding box that contains everything in a KCL file.
///
/// ```shell
/// # get the volume of a file
/// zoo kcl bounding-box my-file.kcl --output-unit mm
/// ```
///
/// ```shell
/// # pass a file from stdin
/// cat my-file.kcl | zoo kcl bounding-box - --output-unit mm
/// ```
///
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclBoundingBox {
    /// The path to the input file.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Output format.
    #[clap(long, short, value_enum)]
    pub format: Option<FormatOutput>,

    /// Output unit.
    #[clap(long = "output-unit", short = 'u', value_enum)]
    pub output_unit: kcmc::units::UnitLength,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclVolume {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let executor_settings = get_modeling_settings_from_project_toml(&filepath)?;

        // Spin up websockets and do the conversion.
        // This will not return until there are files.
        let (resp, session_data) = ctx
            .send_kcl_modeling_cmd(
                "",
                &filepath.display().to_string(),
                &code,
                kittycad_modeling_cmds::ModelingCmd::Volume(
                    kittycad_modeling_cmds::Volume::builder()
                        .entity_ids(vec![]) // get whole model
                        .output_unit(self.output_unit)
                        .build(),
                ),
                executor_settings,
                self.run_options.issue_check(),
            )
            .await?;

        if let kittycad_modeling_cmds::websocket::OkWebSocketResponseData::Modeling {
            modeling_response: kittycad_modeling_cmds::ok_response::OkModelingCmdResponse::Volume(data),
        } = &resp
        {
            // Print the output.
            let format = ctx.format(&self.format)?;
            ctx.io.write_output(&format, &data)?;
        } else {
            anyhow::bail!("Unexpected response from engine: {resp:?}");
        }

        if self.show_trace {
            print_trace_link(&mut ctx.io, &session_data)
        }
        Ok(())
    }
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclBoundingBox {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        let format = ctx.format(&self.format)?;

        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let executor_settings = get_modeling_settings_from_project_toml(&filepath)?;

        // Spin up websockets and do the conversion.
        // This will not return until there are files.
        let (resp, _session_data) = ctx
            .send_kcl_modeling_cmd(
                "",
                &filepath.display().to_string(),
                &code,
                kittycad_modeling_cmds::ModelingCmd::BoundingBox(
                    kittycad_modeling_cmds::BoundingBox::builder()
                        .entity_ids(vec![]) // get whole model
                        .build(),
                ),
                executor_settings,
                self.run_options.issue_check(),
            )
            .await?;

        if let kittycad_modeling_cmds::websocket::OkWebSocketResponseData::Modeling {
            modeling_response: kittycad_modeling_cmds::ok_response::OkModelingCmdResponse::BoundingBox(data),
        } = &resp
        {
            // Print the output.
            let printable_box = bounding_box_rows(data, self.output_unit);
            ctx.io.write_output_for_vec(&format, printable_box)?;
        } else {
            anyhow::bail!("Unexpected response from engine: {resp:?}");
        }

        Ok(())
    }
}

#[derive(Debug, tabled::Tabled, serde::Serialize)]
#[tabled(rename_all = "PascalCase")]
struct BoundingBoxRow {
    property: &'static str,
    axis: &'static str,
    value: f64,
}

fn bounding_box_rows(data: &kcmc::output::BoundingBox, output_unit: UnitLength) -> Vec<BoundingBoxRow> {
    let mm = UnitLength::Millimeters;
    vec![
        BoundingBoxRow {
            property: "Center",
            axis: "x",
            value: mm.convert_to(output_unit, data.center.x),
        },
        BoundingBoxRow {
            property: "Center",
            axis: "y",
            value: mm.convert_to(output_unit, data.center.y),
        },
        BoundingBoxRow {
            property: "Center",
            axis: "z",
            value: mm.convert_to(output_unit, data.center.z),
        },
        BoundingBoxRow {
            property: "Distance",
            axis: "x",
            value: mm.convert_to(output_unit, data.dimensions.x),
        },
        BoundingBoxRow {
            property: "Distance",
            axis: "y",
            value: mm.convert_to(output_unit, data.dimensions.y),
        },
        BoundingBoxRow {
            property: "Distance",
            axis: "z",
            value: mm.convert_to(output_unit, data.dimensions.z),
        },
    ]
}

/// Get the mass of objects in a kcl file.
///
/// ```shell
/// # get the mass of a file
/// zoo kcl mass my-file.kcl --material-density 1.0 --material-density-unit lb-ft3 --output-unit kg
/// ```
///
/// ```shell
/// # pass a file from stdin
/// cat my-file.kcl | zoo kcl mass - --material-density 1.0 --material-density-unit lb-ft3 --output-unit kg
/// ```
///     
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclMass {
    /// The path to the input file.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Material density.
    #[clap(short = 'm', long = "material-density")]
    material_density: f32,

    /// Material density unit.
    #[clap(long = "material-density-unit", value_enum)]
    material_density_unit: kcmc::units::UnitDensity,

    /// Output format.
    #[clap(long, short, value_enum)]
    pub format: Option<FormatOutput>,

    /// Output unit.
    #[clap(long = "output-unit", short = 'u', value_enum)]
    pub output_unit: kcmc::units::UnitMass,

    /// If true, print a link to this request's tracing data.
    #[clap(long, default_value = "false")]
    pub show_trace: bool,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclMass {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        if self.material_density == 0.0 {
            anyhow::bail!("`--material-density` must not be 0.0");
        }

        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let executor_settings = get_modeling_settings_from_project_toml(&filepath)?;

        // Spin up websockets and do the conversion.
        // This will not return until there are files.
        let (resp, session_data) = ctx
            .send_kcl_modeling_cmd(
                "",
                &filepath.display().to_string(),
                &code,
                kittycad_modeling_cmds::ModelingCmd::Mass(
                    kittycad_modeling_cmds::Mass::builder()
                        .entity_ids(vec![]) // get whole model
                        .material_density(self.material_density.into())
                        .material_density_unit(self.material_density_unit)
                        .output_unit(self.output_unit)
                        .build(),
                ),
                executor_settings,
                self.run_options.issue_check(),
            )
            .await?;

        if let kittycad_modeling_cmds::websocket::OkWebSocketResponseData::Modeling {
            modeling_response: kittycad_modeling_cmds::ok_response::OkModelingCmdResponse::Mass(data),
        } = &resp
        {
            // Print the output.
            let format = ctx.format(&self.format)?;
            ctx.io.write_output(&format, &data)?;
        } else {
            anyhow::bail!("Unexpected response from engine: {resp:?}");
        }

        if self.show_trace {
            print_trace_link(&mut ctx.io, &session_data)
        }
        Ok(())
    }
}

/// Get the center of mass of objects in a kcl file.
///
/// ```shell
/// # get the mass of a file
/// zoo kcl center-of-mass my-file.kcl --output-unit mm
/// ```
///     
/// ```shell
/// # pass a file from stdin
/// cat my-file.kcl | zoo kcl center-of-mass - --output-unit mm
/// ```
///     
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclCenterOfMass {
    /// The path to the input file.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Output format.
    #[clap(long, short, value_enum)]
    pub format: Option<FormatOutput>,

    /// Output unit.
    #[clap(long = "output-unit", short = 'u', value_enum)]
    pub output_unit: kcmc::units::UnitLength,

    /// If true, print a link to this request's tracing data.
    #[clap(long, default_value = "false")]
    pub show_trace: bool,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclCenterOfMass {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let executor_settings = get_modeling_settings_from_project_toml(&filepath)?;

        // Spin up websockets and do the conversion.
        // This will not return until there are files.
        let (resp, session_data) = ctx
            .send_kcl_modeling_cmd(
                "",
                &filepath.display().to_string(),
                &code,
                kittycad_modeling_cmds::ModelingCmd::CenterOfMass(
                    kittycad_modeling_cmds::CenterOfMass::builder()
                        .entity_ids(vec![]) // get whole model
                        .output_unit(self.output_unit)
                        .build(),
                ),
                executor_settings,
                self.run_options.issue_check(),
            )
            .await?;

        if let kittycad_modeling_cmds::websocket::OkWebSocketResponseData::Modeling {
            modeling_response: kittycad_modeling_cmds::ok_response::OkModelingCmdResponse::CenterOfMass(data),
        } = &resp
        {
            // Print the output.
            let format = ctx.format(&self.format)?;
            ctx.io.write_output(&format, &data)?;
        } else {
            anyhow::bail!("Unexpected response from engine: {resp:?}");
        }

        if self.show_trace {
            print_trace_link(&mut ctx.io, &session_data)
        }
        Ok(())
    }
}

/// Get the density of objects in a kcl file.
///
/// ```shell
/// # get the density of a file
/// zoo kcl density my-file.kcl --material-mass 1 --material-mass-unit g --output-unit kg:m3
/// ```
///
/// ```shell
/// # pass a file from stdin
/// cat my-file.kcl | zoo kcl density - --material-mass 1 --material-mass-unit g --output-unit kg:m3
/// ```
///
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclDensity {
    /// The path to the input file.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Material mass.
    #[clap(short = 'm', long = "material-mass")]
    material_mass: f32,

    /// The unit of the material mass.
    #[clap(long = "material-mass-unit", value_enum)]
    material_mass_unit: kcmc::units::UnitMass,

    /// Output format.
    #[clap(long, short, value_enum)]
    pub format: Option<FormatOutput>,

    /// Output unit.
    #[clap(long = "output-unit", short = 'u', value_enum)]
    pub output_unit: kcmc::units::UnitDensity,

    /// If true, print a link to this request's tracing data.
    #[clap(long, default_value = "false")]
    pub show_trace: bool,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclDensity {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        if self.material_mass == 0.0 {
            anyhow::bail!("`--material-mass` must not be 0.0");
        }

        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let executor_settings = get_modeling_settings_from_project_toml(&filepath)?;

        // Spin up websockets and do the conversion.
        // This will not return until there are files.
        let (resp, session_data) = ctx
            .send_kcl_modeling_cmd(
                "",
                &filepath.display().to_string(),
                &code,
                kittycad_modeling_cmds::ModelingCmd::Density(
                    kittycad_modeling_cmds::Density::builder()
                        .entity_ids(vec![]) // get whole model
                        .material_mass(self.material_mass.into())
                        .material_mass_unit(self.material_mass_unit)
                        .output_unit(self.output_unit)
                        .build(),
                ),
                executor_settings,
                self.run_options.issue_check(),
            )
            .await?;

        if let kittycad_modeling_cmds::websocket::OkWebSocketResponseData::Modeling {
            modeling_response: kittycad_modeling_cmds::ok_response::OkModelingCmdResponse::Density(data),
        } = &resp
        {
            // Print the output.
            let format = ctx.format(&self.format)?;
            ctx.io.write_output(&format, &data)?;
        } else {
            anyhow::bail!("Unexpected response from engine: {resp:?}");
        }

        if self.show_trace {
            print_trace_link(&mut ctx.io, &session_data)
        }
        Ok(())
    }
}

/// Get the surface area of objects in a kcl file.
///
/// ```shell
/// # get the surface-area of a file
/// zoo kcl surface-area my-file.kcl --output-unit mm2
/// ```
///
/// ```shell
/// # pass a file from stdin
/// cat my-file.kcl | zoo kcl surface-area - --output-unit mm2
/// ```
///
/// By default, this will search the input path for a `project.toml` file to determine any specific execution settings.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclSurfaceArea {
    /// The path to the input file.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Output format.
    #[clap(long, short, value_enum)]
    pub format: Option<FormatOutput>,

    /// Output unit.
    #[clap(long = "output-unit", short = 'u', value_enum)]
    pub output_unit: kcmc::units::UnitArea,

    /// If true, print a link to this request's tracing data.
    #[clap(long, default_value = "false")]
    pub show_trace: bool,

    #[clap(flatten)]
    run_options: KclRunOptions,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclSurfaceArea {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        // Get the contents of the input file.
        let (code, filepath) = ctx.get_code_and_file_path(&self.input).await?;

        // Get the modeling settings from the project.toml if exists.
        let executor_settings = get_modeling_settings_from_project_toml(&filepath)?;

        // Spin up websockets and do the conversion.
        // This will not return until there are files.
        let (resp, session_data) = ctx
            .send_kcl_modeling_cmd(
                "",
                &filepath.display().to_string(),
                &code,
                kittycad_modeling_cmds::ModelingCmd::SurfaceArea(
                    kittycad_modeling_cmds::SurfaceArea::builder()
                        .entity_ids(vec![]) // get whole model
                        .output_unit(self.output_unit)
                        .build(),
                ),
                executor_settings,
                self.run_options.issue_check(),
            )
            .await?;

        if let kittycad_modeling_cmds::websocket::OkWebSocketResponseData::Modeling {
            modeling_response: kittycad_modeling_cmds::ok_response::OkModelingCmdResponse::SurfaceArea(data),
        } = &resp
        {
            // Print the output.
            let format = ctx.format(&self.format)?;
            ctx.io.write_output(&format, &data)?;
        } else {
            anyhow::bail!("Unexpected response from engine: {resp:?}");
        }

        if self.show_trace {
            print_trace_link(&mut ctx.io, &session_data)
        }
        Ok(())
    }
}

/// Lint a KCL file for style issues.
///
/// ```shell
/// # check a file for issues
/// zoo kcl lint my-file.kcl
/// ```
///
/// ```shell
/// # pass a file from stdin
/// cat my-file.kcl | zoo kcl lint -
/// ```
///     
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdKclLint {
    /// The path to the input file.
    /// This can also be the path to a directory containing a main.kcl file.
    /// If you pass `-` as the path, the file will be read from stdin.
    #[clap(name = "input", required = true)]
    pub input: std::path::PathBuf,

    /// Print a long-form description of what the issue is, and the rational
    /// behind why.
    #[clap(long, default_value = "false")]
    pub descriptions: bool,

    /// Show where the offending KCL source code is.
    #[clap(long, short, default_value = "false")]
    pub show_code: bool,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdKclLint {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        // Get the contents of the input file.
        let (code, path) = ctx.get_code_and_file_path(&self.input).await?;
        let path = path.display();

        // Parse the file.
        let program = kcl_lib::Program::parse_no_errs(&code)?;

        for discovered_finding in program.lint_all()? {
            let range = discovered_finding.pos;
            let (through_finding, after) = code
                .split_at_checked(range.end())
                .context("Invalid KCL lint end offset")?;
            let (before, highlighted) = through_finding
                .split_at_checked(range.start())
                .context("Invalid KCL lint start offset")?;
            let prefix = before.rsplit('\n').next().unwrap_or_default();

            let title = if discovered_finding.description.is_empty() {
                discovered_finding.finding.title.to_owned()
            } else {
                format!(
                    "{} ({})",
                    discovered_finding.finding.title, discovered_finding.description
                )
            };

            writeln!(
                ctx.io.out,
                "{}:{}:{}: [{}] {}",
                path,
                before.split('\n').count(),
                prefix.chars().count() + 1,
                discovered_finding.finding.code,
                title,
            )?;

            if self.descriptions {
                writeln!(ctx.io.out, "\n{}", discovered_finding.finding.description)?;
            }

            if self.show_code {
                let suffix = after.lines().next().unwrap_or_default();
                if ctx.io.color_enabled() {
                    writeln!(
                        ctx.io.out,
                        "\n\x1b[38;5;248m{prefix}\x1b[38;5;208;1m{highlighted}\x1b[38;5;248m{suffix}\x1b[0m",
                    )?;
                } else {
                    writeln!(ctx.io.out, "\n{prefix}{highlighted}{suffix}")?;
                }
                if !highlighted.contains('\n') {
                    // Leave tab stops to the terminal, even inside the highlighted expression.
                    let fill_cells = |text: &str, fill: &str| {
                        text.split('\t')
                            .map(|part| fill.repeat(ratatui::text::Span::raw(part).width()))
                            .collect::<Vec<_>>()
                            .join("\t")
                    };
                    writeln!(
                        ctx.io.out,
                        "{}{} ↖ right here",
                        fill_cells(prefix, " "),
                        fill_cells(highlighted, "▔")
                    )?;
                }
                writeln!(ctx.io.out, "\n")?;
            }
        }

        Ok(())
    }
}

/// Get the extension for a path buffer.
pub fn get_extension(path: std::path::PathBuf) -> String {
    path.into_boxed_path()
        .extension()
        .unwrap_or_default()
        .to_str()
        .unwrap_or("")
        .to_string()
}

fn print_trace_link(io: &mut IoStreams, session_data: &Option<ModelingSessionData>) {
    let Some(data) = session_data else {
        return;
    };
    let api_call_id = &data.api_call_id;
    let link = format!(
        "https://ui.honeycomb.io/kittycad/environments/prod/datasets/api-deux?query=%7B%22time_range%22%3A7200%2C%22granularity%22%3A0%2C%22calculations%22%3A%5B%7B%22op%22%3A%22COUNT%22%7D%5D%2C%22filters%22%3A%5B%7B%22column%22%3A%22api_call.id%22%2C%22op%22%3A%22%3D%22%2C%22value%22%3A%22{api_call_id}%22%7D%5D%2C%22filter_combination%22%3A%22AND%22%2C%22limit%22%3A1000%7D"
    );
    let _ = writeln!(
        io.out,
        "Was this request slow? Send a Zoo employee this link:\n----\n{link}"
    );
}

#[derive(Clone, Debug)]
/// selectively mutable wrapper around executor settings.
/// enforces heartbeats and geo only settings in "parse don't validate" style
pub struct CliExecutorSettings(kcl_lib::ExecutorSettings);

impl CliExecutorSettings {
    fn new(mut settings: kcl_lib::ExecutorSettings) -> Self {
        settings.geometry_only = true;
        Self(Self::with_heartbeats(settings))
    }

    /// Send a heartbeat every N seconds.
    pub const HEARTBEATS: u64 = 3;

    fn with_heartbeats(mut settings: kcl_lib::ExecutorSettings) -> kcl_lib::ExecutorSettings {
        if settings.heartbeats.is_none() {
            settings.heartbeats = Some(Self::HEARTBEATS);
        }
        settings
    }

    /// consume to produce settings when ready to use
    pub fn inner(self) -> kcl_lib::ExecutorSettings {
        self.0
    }

    /// add the current file path to the ExecutorSettings
    pub fn with_current_file(&mut self, path: TypedPath) {
        self.0.with_current_file(path);
    }

    fn with_ssao(&mut self) {
        self.0.enable_ssao = true;
    }

    fn with_replay(&mut self, replay: Option<String>) {
        self.0.replay = replay;
    }
}

/// Look for a `project.toml` file the same directory as the input file.
/// Use that for the engine settings.
pub fn get_modeling_settings_from_project_toml(input: &std::path::Path) -> Result<CliExecutorSettings> {
    // Create the default settings from the src unit if given.
    let mut default_settings: kcl_lib::ExecutorSettings = Default::default();
    let typed_path = TypedPath::from(input.display().to_string().as_str());
    default_settings.with_current_file(typed_path);

    // Check if the path was stdin.
    if input.to_str() == Some("-") {
        return Ok(CliExecutorSettings::new(default_settings));
    }

    // Make it a path.
    let input = std::path::Path::new(input);
    // Ensure the path exists.
    if !input.exists() {
        let input_display = input.display().to_string();
        anyhow::bail!("file `{input_display}` does not exist");
    }
    // Get the directory if we don't already have one.
    let dir = if input.is_dir() {
        input.to_path_buf()
    } else {
        input
            .parent()
            .ok_or_else(|| {
                let input_display = input.display().to_string();
                anyhow::anyhow!("could not get parent directory of `{input_display}`")
            })?
            .to_path_buf()
    };

    // Look for a `project.toml` file in the directory.
    let project_toml = find_project_toml(&dir)?;
    if let Some(project_toml) = project_toml {
        let project_toml = crate::project::read_project_configuration(&project_toml)?;
        let mut settings: kcl_lib::ExecutorSettings = project_toml.into();
        let typed_path = TypedPath::from(input.display().to_string().as_str());
        settings.with_current_file(typed_path);
        Ok(CliExecutorSettings::new(settings))
    } else {
        Ok(CliExecutorSettings::new(default_settings))
    }
}

/// Search recursively for a project.toml in parents.
pub fn find_project_toml(path: &std::path::Path) -> Result<Option<std::path::PathBuf>> {
    let mut path = path.to_path_buf();
    loop {
        let project_toml = path.join("project.toml");
        if project_toml.exists() {
            return Ok(Some(project_toml));
        }
        if !path.pop() {
            return Ok(None);
        }
    }
}

/// Make the exported file have a deterministic date for git and version control etc.
pub fn write_deterministic_export(file_path: &std::path::Path, file_contents: &[u8]) -> Result<()> {
    if let Ok(contents) = std::str::from_utf8(file_contents) {
        let mut content = contents.to_string();

        // Create a regex pattern for finding the date.
        let re = regex::Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+\+\d{2}:\d{2}")?;

        // Replace all occurrences.
        content = re.replace_all(&content, "1970-01-01T00:00:00.0+00:00").to_string();

        // Write the modified content back to the file.
        std::fs::write(file_path, content)?;
    } else {
        // Write the content back to the file.
        std::fs::write(file_path, file_contents)?;
    }

    Ok(())
}

/// Generate snapshots from 4 perspectives: front/side/top/isometric.
fn four_sides_view(camera_style: CameraStyle, padding: f32, format: kcmc::ImageFormat) -> Vec<kcmc::ModelingCmd> {
    let snap = kcmc::ModelingCmd::TakeSnapshot(kcmc::TakeSnapshot::builder().format(format).build());

    let zoom = kcmc::ModelingCmd::ZoomToFit(
        kcmc::ZoomToFit::builder()
            .animated(false)
            .object_ids(Default::default())
            .padding(padding)
            .build(),
    );

    let camera_style = match camera_style {
        CameraStyle::Perspective => kcmc::ModelingCmd::DefaultCameraSetPerspective(
            kcmc::DefaultCameraSetPerspective::builder()
                .maybe_parameters(None)
                .build(),
        ),
        CameraStyle::Ortho => {
            kcmc::ModelingCmd::DefaultCameraSetOrthographic(kcmc::DefaultCameraSetOrthographic::builder().build())
        }
    };

    vec![
        camera_style,
        camera_angles::front(),
        zoom.clone(),
        snap.clone(),
        camera_angles::right_side(),
        zoom.clone(),
        snap.clone(),
        camera_angles::top(),
        zoom.clone(),
        snap.clone(),
        camera_angles::iso(),
        zoom,
        snap,
    ]
}

/// Generate snapshots from given perspective.
fn one_sided_view(
    angle: kcmc::ModelingCmd,
    camera_style: CameraStyle,
    padding: f32,
    format: kcmc::ImageFormat,
) -> Vec<kcmc::ModelingCmd> {
    let snap = kcmc::ModelingCmd::TakeSnapshot(kcmc::TakeSnapshot::builder().format(format).build());

    let zoom = kcmc::ModelingCmd::ZoomToFit(
        kcmc::ZoomToFit::builder()
            .animated(false)
            .object_ids(Default::default())
            .padding(padding)
            .build(),
    );

    let camera_style = match camera_style {
        CameraStyle::Perspective => kcmc::ModelingCmd::DefaultCameraSetPerspective(
            kcmc::DefaultCameraSetPerspective::builder()
                .maybe_parameters(None)
                .build(),
        ),
        CameraStyle::Ortho => {
            kcmc::ModelingCmd::DefaultCameraSetOrthographic(kcmc::DefaultCameraSetOrthographic::builder().build())
        }
    };

    vec![camera_style, angle, zoom, snap]
}

fn combine_quadrants(
    top_left: &DynamicImage,
    top_right: &DynamicImage,
    bottom_left: &DynamicImage,
    bottom_right: &DynamicImage,
    output_path: &Path,
    output_format: kcmc::ImageFormat,
) -> Result<()> {
    use image::GenericImage;
    use image::GenericImageView;
    use image::ImageBuffer;
    use image::Rgba;
    let (w, h) = top_left.dimensions();

    // Sanity checks
    for img in [top_right, bottom_left, bottom_right] {
        if img.dimensions() != (w, h) {
            anyhow::bail!(
                "All images must have the same dimensions. Expected {}x{}, got {}x{}",
                w,
                h,
                img.width(),
                img.height()
            );
        }
    }

    // Create output image (2w × 2h)
    let mut out: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::new(w * 2, h * 2);

    // Copy pixels into each quadrant
    // This error should never occur,
    // because the `copy_from` only returns an error if the
    // destination image is too small to fit the image being pasted,
    // and we specifically calculated the dimensions to fit all 4 images.
    out.copy_from(top_left, 0, 0)
        .context("not enough room to paste image")?;
    out.copy_from(top_right, w, 0)
        .context("not enough room to paste image")?;
    out.copy_from(bottom_left, 0, h)
        .context("not enough room to paste image")?;
    out.copy_from(bottom_right, w, h)
        .context("not enough room to paste image")?;

    match output_format {
        kcmc::ImageFormat::Png => {
            out.save(output_path)?;
        }
        kcmc::ImageFormat::Jpeg => {
            let rgb = image::DynamicImage::ImageRgba8(out).to_rgb8();
            rgb.save(output_path)?;
        }
        other => {
            anyhow::bail!("Unknown image format {other:?}")
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kcl_lib::ExecutorSettings;

    use super::*;

    #[test]
    fn geo_only_executor_settings_enforces_geo_only() {
        let settings = ExecutorSettings {
            geometry_only: false,
            ..Default::default()
        };
        let geo_only_settings = CliExecutorSettings::new(settings);
        assert!(
            geo_only_settings.inner().geometry_only,
            "expected geometry_only to be true"
        );
    }

    #[test]
    fn geo_only_executor_settings_adds_missing_heartbeats() {
        let settings = ExecutorSettings {
            heartbeats: None,
            ..Default::default()
        };
        let geo_only_settings = CliExecutorSettings::new(settings);
        assert_eq!(
            geo_only_settings.inner().heartbeats,
            Some(CliExecutorSettings::HEARTBEATS)
        );
    }

    #[test]
    fn geo_only_executor_settings_respects_existing_heartbeats() {
        let settings = ExecutorSettings {
            heartbeats: Some(17),
            ..Default::default()
        };
        let geo_only_settings = CliExecutorSettings::new(settings);
        assert_eq!(geo_only_settings.inner().heartbeats, Some(17));
    }

    #[test]
    fn with_heartbeats_adds_cli_default() {
        let settings = CliExecutorSettings::with_heartbeats(kcl_lib::ExecutorSettings::default());

        assert_eq!(settings.heartbeats, Some(CliExecutorSettings::HEARTBEATS));
    }

    #[test]
    fn with_heartbeats_preserves_explicit_setting() {
        let settings = kcl_lib::ExecutorSettings {
            heartbeats: Some(17),
            ..Default::default()
        };

        let settings = CliExecutorSettings::with_heartbeats(settings);

        assert_eq!(settings.heartbeats, Some(17));
    }

    #[test]
    fn project_modeling_settings_enable_heartbeats() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("main.kcl");
        std::fs::write(&input, "cube(1)\n").unwrap();

        let settings = get_modeling_settings_from_project_toml(&input).unwrap();

        assert_eq!(settings.inner().heartbeats, Some(CliExecutorSettings::HEARTBEATS));
    }
}
