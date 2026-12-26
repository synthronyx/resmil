use clap::{Parser, ValueEnum};
use rayon::prelude::*;
use resmil::{timeline::SmilState, usvg, utils, SmilTimeline};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "resmil")]
struct Cli {
    #[arg(value_name = "INPUT")]
    input: PathBuf,
    #[arg(value_name = "OUTPUT")]
    output: PathBuf,
    /// Output width. If omitted, inferred from SVG size/viewBox.
    #[arg(short = 'W', long)]
    width: Option<u32>,
    /// Output height. If omitted, inferred from SVG size/viewBox.
    #[arg(short = 'H', long)]
    height: Option<u32>,
    #[arg(short = 'f', long, default_value = "60")]
    fps: f64,
    #[arg(short = 'd', long)]
    duration: Option<f64>,
    /// For PNG output, render only these comma-separated timestamps in milliseconds.
    #[arg(long, value_name = "MS_LIST")]
    timestamps_ms: Option<String>,
    #[arg(short = 'r', long, value_enum)]
    resolution: Option<ResolutionPreset>,
    #[arg(short = 't', long, value_enum, default_value = "mp4")]
    format: OutputFormat,
    /// Fail (exit non-zero) if the SVG uses features the renderer cannot
    /// honor (unsupported filters, CSS animations, event-based SMIL, …)
    /// instead of printing warnings and rendering best-effort.
    #[arg(long)]
    strict: bool,
    /// Render with a transparent background instead of opaque white
    /// (meaningful for PNG output; MP4/yuv420p has no alpha channel).
    #[arg(long)]
    transparent: bool,
    /// x264 preset for MP4 output (e.g. ultrafast, superfast, medium).
    #[arg(long, default_value = "ultrafast")]
    ffmpeg_preset: String,
    /// Encoder threads for ffmpeg (input and output side).
    #[arg(long, default_value_t = 4)]
    ffmpeg_threads: u32,
}

/// RAII wrapper so an early `?` return still reaps the ffmpeg child
/// instead of leaving it zombie/detached (Phase 5 early-error cleanup).
struct FfmpegChild(std::process::Child);
impl std::ops::Deref for FfmpegChild {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target { &self.0 }
}
impl std::ops::DerefMut for FfmpegChild {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 }
}
impl Drop for FfmpegChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum ResolutionPreset {
    Hd1080p,
    Uhd4k,
    Sd480p,
}
#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Png,
    Mp4,
}

/// Per-render usvg options: shared fontdb clone + this SVG's @font-face
/// fonts (loaded into the clone so documents cannot pollute each other).
fn render_usvg_options(svg: &str, input_path: &std::path::Path) -> usvg::Options {
    let mut db = utils::system_fontdb().clone();
    let base_dir = input_path.parent();
    let loaded = utils::load_font_faces_from_svg(svg, &mut db, base_dir);
    if loaded > 0 {
        eprintln!("Loaded {loaded} @font-face font(s) from SVG");
    }
    // Initial font-family (Blink: UA standard/serif font) — NOT sans.
    // Generic sans-serif/serif/monospace resolution lives in the shared
    // fontdb (utils::system_fontdb preference picks).
    usvg::Options {
        keep_named_groups: true,
        font_family: utils::preferred_serif_family(),
        fontdb: db,
        ..Default::default()
    }
}

struct CpuThreadContext {
    // Retained path parses the base tree once per thread; the
    // non-retained (XML fallback) path parses a fresh tree per frame
    // but still reuses this surface instead of allocating one per frame.
    tree: Option<usvg::Tree>,
    cache: Option<resmil::skia_renderer::TreeRenderCache>,
    surface: skia_safe::Surface,
    // Identity of the SVG/dimensions this context was built for. The SVG
    // bytes Arc lives for the whole render, so its allocation address is a
    // stable key; rebuild on mismatch instead of reusing the first job's
    // tree/surface (matters when embedded/reused in-process).
    svg_key: usize,
    width: u32,
    height: u32,
}

thread_local! {
    static CPU_THREAD_TREE_CACHE: std::cell::RefCell<Option<CpuThreadContext>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` with this thread's reusable CPU context (surface, and for the
/// retained path the once-parsed base tree + render cache), rebuilding
/// it when the SVG/dimensions changed.
fn with_cpu_thread_ctx<R>(
    svg_key: usize,
    width: u32,
    height: u32,
    retained: bool,
    build_tree: impl FnOnce() -> Option<(Option<usvg::Tree>, Option<resmil::skia_renderer::TreeRenderCache>)>,
    f: impl FnOnce(&mut CpuThreadContext) -> R,
) -> Option<R> {
    CPU_THREAD_TREE_CACHE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let stale = guard.as_ref().is_some_and(|ctx| {
            ctx.svg_key != svg_key || ctx.width != width || ctx.height != height
        });
        if stale {
            *guard = None;
        }
        if guard.is_none() {
            let (tree, cache) = if retained {
                build_tree()?
            } else {
                (None, None)
            };
            let surface = skia_safe::surfaces::raster_n32_premul((width as i32, height as i32))?;
            *guard = Some(CpuThreadContext {
                tree,
                cache,
                surface,
                svg_key,
                width,
                height,
            });
        }
        guard.as_mut().map(f)
    })
}

// In usvg 0.23, Options takes a reference to fontdb via OptionsRef

#[derive(Default, Clone, Copy)]
struct RenderPhaseStats {
    rendered_frames: u32,
    reused_frames: u32,
    retained_frames: u32,
    xml_mutation: Duration,
    usvg_parse: Duration,
    raster: Duration,
    png_encode: Duration,
    output_write: Duration,
    ffmpeg_finalize: Duration,
}

impl RenderPhaseStats {
    fn merge(&mut self, other: Self) {
        self.rendered_frames += other.rendered_frames;
        self.reused_frames += other.reused_frames;
        self.retained_frames += other.retained_frames;
        self.xml_mutation += other.xml_mutation;
        self.usvg_parse += other.usvg_parse;
        self.raster += other.raster;
        self.png_encode += other.png_encode;
        self.output_write += other.output_write;
        self.ffmpeg_finalize += other.ffmpeg_finalize;
    }
}

#[allow(dead_code)]
struct AsyncFrameWriter {
    sender: Option<mpsc::SyncSender<Vec<u8>>>,
    recycle_rx: mpsc::Receiver<Vec<u8>>,
    join_handle: Option<thread::JoinHandle<std::io::Result<Duration>>>,
    local_pool: Vec<Vec<u8>>,
}

#[allow(dead_code)]
impl AsyncFrameWriter {
    fn new(stdin: std::process::ChildStdin, pool_size: usize) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(pool_size.max(1));
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(pool_size.max(1));
        let join_handle = thread::spawn(move || -> std::io::Result<Duration> {
            use std::io::Write;

            let mut stdin = stdin;
            let mut total_write = Duration::default();
            for mut frame in receiver {
                let write_start = Instant::now();
                stdin.write_all(&frame)?;
                total_write += write_start.elapsed();
                frame.clear();
                let _ = recycle_tx.try_send(frame);
            }
            stdin.flush()?;
            Ok(total_write)
        });

        Self {
            sender: Some(sender),
            recycle_rx,
            join_handle: Some(join_handle),
            local_pool: (0..pool_size.max(1)).map(|_| Vec::new()).collect(),
        }
    }

    fn acquire_buffer(&mut self) -> Vec<u8> {
        while let Ok(buf) = self.recycle_rx.try_recv() {
            if self.local_pool.len() < 8 {
                self.local_pool.push(buf);
            }
        }

        self.local_pool.pop().unwrap_or_default()
    }

    fn send_frame(&mut self, frame: Vec<u8>) -> std::io::Result<()> {
        self.sender
            .as_ref()
            .expect("async frame writer sender")
            .send(frame)
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "async frame writer stopped unexpectedly",
                )
            })
    }

    fn finish(mut self) -> std::io::Result<Duration> {
        drop(self.sender.take());
        self.join_handle
            .take()
            .expect("async frame writer join handle")
            .join()
            .map_err(|_| std::io::Error::other("async frame writer panicked"))?
    }
}

impl Drop for AsyncFrameWriter {
    fn drop(&mut self) {
        // Early-error paths drop the writer without finish(): close the
        // channel and reap the writer thread instead of detaching it.
        drop(self.sender.take());
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let raw_svg_data = fs::read_to_string(&cli.input)?;
    // Warn on the RAW svg: prepare_svg_for_rendering strips some unsupported
    // primitives (feTurbulence etc.), which must still be reported.
    let usvg_options = render_usvg_options(&raw_svg_data, &cli.input);
    let feature_warnings = utils::unsupported_feature_warnings(&raw_svg_data);
    let svg_data = utils::prepare_svg_for_rendering(&raw_svg_data);
    for warning in &feature_warnings {
        eprintln!("warning: {warning}");
    }
    if cli.strict && !feature_warnings.is_empty() {
        return Err(format!(
            "--strict: {} unsupported feature(s): {}",
            feature_warnings.len(),
            feature_warnings.join("; ")
        )
        .into());
    }

    let (mut width, mut height) = (cli.width, cli.height);
    if let Some(res) = cli.resolution {
        match res {
            ResolutionPreset::Hd1080p => {
                (width, height) = (Some(1920), Some(1080));
            }
            ResolutionPreset::Uhd4k => {
                (width, height) = (Some(3840), Some(2160));
            }
            ResolutionPreset::Sd480p => {
                (width, height) = (Some(854), Some(480));
            }
        }
    }

    // The dimension-inference parse doubles as the later retained-path
    // base tree parse (single-parse startup): keep the tree instead of
    // parsing the SVG twice.
    let mut base_tree: Option<usvg::Tree> = None;
    let mut base_tree_attempted = false;
    if width.is_none() || height.is_none() {
        base_tree_attempted = true;
        match usvg::Tree::from_str(&svg_data, &usvg_options.to_ref()) {
            Ok(tree) => {
                let svg_w = tree.svg_node().size.width().round().max(1.0) as u32;
                let svg_h = tree.svg_node().size.height().round().max(1.0) as u32;
                base_tree = Some(tree);

                match (width, height) {
                    (None, None) => {
                        width = Some(svg_w);
                        height = Some(svg_h);
                    }
                    (Some(w), None) if svg_w > 0 => {
                        let inferred_h = ((w as f64) * (svg_h as f64 / svg_w as f64))
                            .round()
                            .max(1.0);
                        height = Some(inferred_h as u32);
                    }
                    (None, Some(h)) if svg_h > 0 => {
                        let inferred_w = ((h as f64) * (svg_w as f64 / svg_h as f64))
                            .round()
                            .max(1.0);
                        width = Some(inferred_w as u32);
                    }
                    _ => {}
                }
            }
            Err(_) => {
                eprintln!(
                    "Could not infer SVG dimensions from input; using defaults for missing values."
                );
            }
        }
    }

    let width = width.unwrap_or(1920);
    let height = height.unwrap_or(1080);

    // Sanity caps: refuse absurd jobs before allocating frame state/buffers.
    if !cli.fps.is_finite() || cli.fps <= 0.0 || cli.fps > 240.0 {
        return Err(format!("fps out of supported range (0, 240]: {}", cli.fps).into());
    }
    if let Some(d) = cli.duration {
        if !d.is_finite() || d <= 0.0 {
            return Err(format!("duration must be positive and finite: {d}").into());
        }
    }
    if width > 16384 || height > 16384 || (width as u64) * (height as u64) > 64_000_000 {
        return Err(format!(
            "output dimensions {width}x{height} exceed caps (max 16384 per side, 64MP total)"
        )
        .into());
    }

    let timeline = SmilTimeline::parse(&svg_data)?;
    // CSS transitions: Blink runs them off SMIL-driven value changes too, so a
    // `<set>` that snaps in one frame fades over the declared duration there.
    // The engine is sequential by nature (each frame compares with the
    // previous one); frames are stepped in ascending time order below.
    let mut transitions = resmil::transition::TransitionEngine::parse(&svg_data);
    transitions.note_primitives(&timeline.primitives);

    let timeline = Arc::new(timeline);

    let render_duration_ms = if let Some(d) = cli.duration {
        d * 1000.0
    } else if timeline.duration_ms.is_finite() && timeline.duration_ms > 0.0 {
        timeline.duration_ms
    } else {
        eprintln!(
            "Could not infer finite animation duration; defaulting to 5s. Use --duration to override."
        );
        5000.0
    };

    let sparse_frame_indices = if let Some(raw) = cli.timestamps_ms.as_deref() {
        if cli.format != OutputFormat::Png {
            return Err("--timestamps-ms is only supported with PNG output".into());
        }
        Some(parse_timestamp_frame_indices(raw, cli.fps)?)
    } else {
        None
    };

    // Include endpoint sample so events that begin exactly at inferred duration
    // (common with chained/discrete <set>) are visible in the output.
    let sequential_frame_count =
        (((render_duration_ms / 1000.0) * cli.fps).ceil().max(1.0) as u32) + 1;
    if sequential_frame_count > 216_000 {
        return Err(format!(
            "frame count {sequential_frame_count} exceeds cap of 216000 (1h @ 60fps); \
             render in segments or lower fps/duration"
        )
        .into());
    }
    let frame_count = sparse_frame_indices
        .as_ref()
        .and_then(|frames| frames.last().copied().map(|frame| frame + 1))
        .map_or(sequential_frame_count, |sparse_count| {
            sequential_frame_count.max(sparse_count)
        });
    let output_frames: Vec<u32> = sparse_frame_indices
        .clone()
        .unwrap_or_else(|| (0..frame_count).collect());
    let output_frame_count = output_frames.len() as u32;

    println!(
        "Rendering {} frames (single-parse architecture)...",
        output_frame_count,
    );

    // Capture ffmpeg stderr (tail) so failures surface ffmpeg's own message
    // instead of a bare BrokenPipe.
    let ffmpeg_log: Arc<std::sync::Mutex<std::collections::VecDeque<String>>> =
        Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let mut ffmpeg_log_thread: Option<thread::JoinHandle<()>> = None;
    let mut ffmpeg_process: Option<FfmpegChild> = if cli.format == OutputFormat::Mp4 {
        let size_str = format!("{}x{}", width, height);
        let fps_str = cli.fps.to_string();
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.arg("-y")
            .arg("-loglevel")
            .arg("error")
            .arg("-threads")
            .arg(cli.ffmpeg_threads.to_string())
            .arg("-f")
            .arg("rawvideo")
            .arg("-pix_fmt")
            .arg("rgba")
            .arg("-s")
            .arg(&size_str)
            .arg("-r")
            .arg(&fps_str)
            .arg("-i")
            .arg("-")
            .arg("-c:v")
            .arg("libx264")
            .arg("-pix_fmt")
            .arg("yuv420p")
            .arg("-preset")
            .arg(&cli.ffmpeg_preset)
            .arg("-threads")
            .arg(cli.ffmpeg_threads.to_string())
            .arg(&cli.output)
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut proc = FfmpegChild(cmd.spawn()?);
        if let Some(stderr) = proc.stderr.take() {
            let log = Arc::clone(&ffmpeg_log);
            ffmpeg_log_thread = Some(thread::spawn(move || {
                use std::io::{BufRead, BufReader};
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if let Ok(mut q) = log.lock() {
                        q.push_back(line);
                        while q.len() > 20 {
                            q.pop_front();
                        }
                    }
                }
            }));
        }
        Some(proc)
    } else {
        fs::create_dir_all(&cli.output).ok();
        None
    };
    // Cap concurrent rendered-frame buffers by bytes (16 frames at 4K
    // RGBA would be ~530 MB); smaller frames keep the 16-frame batch.
    let frame_bytes = (width as usize * height as usize * 4).max(1);
    let chunk_size = if cli.format == OutputFormat::Mp4 {
        (256usize * 1024 * 1024 / frame_bytes).clamp(1, 16)
    } else {
        16
    };
    let mut async_frame_writer = if cli.format == OutputFormat::Mp4 {
        let pool_size = 8;
        ffmpeg_process
            .as_mut()
            .and_then(|proc| proc.stdin.take())
            .map(|stdin| AsyncFrameWriter::new(stdin, pool_size))
    } else {
        None
    };

    // Store SVG bytes for parallel parsing
    let svg_bytes = Arc::new(svg_data.as_bytes().to_vec());

    // Frame dedup is streaming: states are evaluated per batch inside
    // the render loop (with a one-frame peek), so memory stays bounded
    // by the batch size regardless of video length.

    // Only keep the last rendered frame for duplication (streaming architecture)
    let mut last_rendered_frame: Option<Vec<u8>> = None;
    // Frames that failed to render (substituted with duplicates/blanks to
    // preserve MP4 timing); reported as an error at the end.
    let mut failed_frames: u32 = 0;
    let mut phase_stats = RenderPhaseStats::default();

    let render_start = Instant::now();

    let bg_color = match (utils::svg_background_color(&svg_data), cli.transparent) {
        (Some(color), true) => skia_safe::Color::from_argb(color.alpha, color.red, color.green, color.blue),
        (Some(color), false) => {
            let alpha = u16::from(color.alpha);
            let over_white = |channel| ((u16::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
            skia_safe::Color::from_rgb(over_white(color.red), over_white(color.green), over_white(color.blue))
        }
        (None, true) => skia_safe::Color::TRANSPARENT,
        (None, false) => skia_safe::Color::WHITE,
    };

    // Pre-parse base tree once for retained path; reuse the
    // dimension-inference parse when it already happened.
    let base_tree: Option<usvg::Tree> = if base_tree_attempted {
        base_tree
    } else {
        match usvg::Tree::from_str(&svg_data, &usvg_options.to_ref()) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("Base tree parse failed: {} — will use XML fallback", e);
                None
            }
        }
    };
    let base_tree_cache = base_tree
        .as_ref()
        .map(resmil::skia_renderer::TreeRenderCache::build);

    let retained_plan = base_tree
        .as_ref()
        .map(|tree| resmil::scene::classify_retained_render(&timeline.primitives, tree));

    if let Some(plan) = retained_plan.as_ref() {
        let backend_name = "CPU";
        if plan.eligible {
            eprintln!("Retained {backend_name} path: enabled (state overlays on base usvg tree)");
        } else if let Some(reason) = &plan.reason {
            eprintln!("Retained {backend_name} path: disabled ({reason})");
        } else {
            eprintln!("Retained {backend_name} path: disabled");
        }
    }

    let output_frames = Arc::new(output_frames);
    let mut output_pos = 0usize;
    let mut prev_state: Option<SmilState> = None;
    let mut pending_state: Option<SmilState> = None;
    while output_pos < output_frames.len() {
        let cur_state = match pending_state.take() {
            Some(state) => state,
            None => {
                let time_ms = (output_frames[output_pos] as f64 / cli.fps) * 1000.0;
                let mut state = timeline.get_state(time_ms);
                transitions.advance(&timeline, cli.fps, &mut state, time_ms);
                state
            }
        };
        if prev_state.as_ref() == Some(&cur_state) {
            // Duplicate: reuse last rendered frame
            let frame = output_frames[output_pos];
            if let Some(ref data) = last_rendered_frame {
                phase_stats.reused_frames += 1;
                if let Some(writer) = async_frame_writer.as_mut() {
                    writer.send_frame(data.clone())?;
                } else {
                    let output_start = Instant::now();
                    write_frame_output(&mut ffmpeg_process, &cli.output, frame, data)?;
                    phase_stats.output_write += output_start.elapsed();
                }
                print_progress(output_pos as u32, output_frame_count);
            } else {
                // No good frame to reuse (e.g. every prior render failed):
                // emit a blank instead of silently dropping the frame.
                eprintln!("Frame {} has no reusable prior frame; substituting blank", frame);
                failed_frames += 1;
                if let Some(writer) = async_frame_writer.as_mut() {
                    send_fallback_frame(writer, &last_rendered_frame, width, height);
                } else {
                    write_fallback_frame(
                        &mut ffmpeg_process,
                        &cli.output,
                        frame,
                        &last_rendered_frame,
                        width,
                        height,
                        cli.format,
                    )?;
                }
                print_progress(output_pos as u32, output_frame_count);
            }
            output_pos += 1;
            continue;
        }
        // Collect batch of consecutive frames that need rendering
        let mut batch: Vec<(usize, SmilState)> = vec![(output_pos, cur_state)];
        while batch.len() < chunk_size {
            let next_pos = output_pos + batch.len();
            if next_pos >= output_frames.len() {
                break;
            }
            let next_ms = (output_frames[next_pos] as f64 / cli.fps) * 1000.0;
            let mut ns = timeline.get_state(next_ms);
            transitions.advance(&timeline, cli.fps, &mut ns, next_ms);
            if Some(&ns) == batch.last().map(|(_, st)| st) {
                pending_state = Some(ns);
                break;
            }
            batch.push((next_pos, ns));
        }
        let next_is_dup = pending_state.is_some();
        let last_batch_pos = batch.last().unwrap().0;
        let batch_len = batch.len();
        prev_state = Some(batch.last().unwrap().1.clone());
        {
            // Render batch
            let svg_data_ref = Arc::clone(&svg_bytes);
            let output_frames_ref = Arc::clone(&output_frames);

            let use_retained = retained_plan
                .as_ref()
                .map(|plan| plan.eligible)
                .unwrap_or(false);
                // Parallel rendering for CPU backend (skia). Frame
                // buffers are pooled: pre-acquire from the async writer
                // (which recycles them after writing to ffmpeg) so tasks
                // render into recycled allocations instead of cloning
                // a thread-local buffer per frame.
                let buffer_pool: Arc<std::sync::Mutex<Vec<Vec<u8>>>> =
                    Arc::new(std::sync::Mutex::new(Vec::new()));
                if let Some(writer) = async_frame_writer.as_mut() {
                    let mut pool = buffer_pool.lock().unwrap();
                    while pool.len() < batch_len {
                        pool.push(writer.acquire_buffer());
                    }
                }
                let mut frames: Vec<(usize, u32, Vec<u8>, RenderPhaseStats)> = batch
                    .into_par_iter()
                    .map(|(frame_pos, state)| {
                        let frame = output_frames_ref[frame_pos];
                        let mut stats = RenderPhaseStats {
                            rendered_frames: 1,
                            ..RenderPhaseStats::default()
                        };

                        let pixels_opt = if use_retained {
                            stats.retained_frames += 1;
                            let raster_start = Instant::now();
                            let pixels = with_cpu_thread_ctx(
                                Arc::as_ptr(&svg_data_ref) as usize,
                                width,
                                height,
                                true,
                                || {
                                    let svg_str = std::str::from_utf8(&svg_data_ref).unwrap();
                                    usvg::Tree::from_str(svg_str, &usvg_options.to_ref()).ok().map(|tree| {
                                        let cache = resmil::skia_renderer::TreeRenderCache::build(&tree);
                                        (Some(tree), Some(cache))
                                    })
                                },
                                |ctx| {
                                    let mut buffer = buffer_pool.lock().unwrap().pop().unwrap_or_default();
                                    let ok = resmil::skia_renderer::render_tree_to_surface_with_state_into_bg(
                                        &mut ctx.surface,
                                        ctx.tree.as_ref().unwrap(),
                                        width,
                                        height,
                                        &state,
                                        ctx.cache.as_ref(),
                                        &mut buffer,
                                        bg_color,
                                    );
                                    if ok {
                                        Some(buffer)
                                    } else {
                                        buffer_pool.lock().unwrap().push(buffer);
                                        None
                                    }
                                },
                            )
                            .flatten();
                            stats.raster += raster_start.elapsed();
                            pixels
                        } else {
                            let svg_str = std::str::from_utf8(&svg_data_ref).unwrap();
                            let mutate_start = Instant::now();
                            let mutated_svg = resmil::xml_mutator::apply_state_to_svg(svg_str, &state);
                            stats.xml_mutation += mutate_start.elapsed();

                    
                            let parse_start = Instant::now();
                            let tree = match usvg::Tree::from_str(&mutated_svg, &usvg_options.to_ref()) {
                                Ok(t) => {
                                    stats.usvg_parse += parse_start.elapsed();
                                    t
                                }
                                Err(e) => {
                                    stats.usvg_parse += parse_start.elapsed();
                                    eprintln!("Frame {} SVG parse error: {}", frame, e);
                                    return (frame_pos, frame, Vec::new(), stats);
                                }
                            };

                            let raster_start = Instant::now();
                            let pixels = with_cpu_thread_ctx(
                                Arc::as_ptr(&svg_data_ref) as usize,
                                width,
                                height,
                                false,
                                || None,
                                |ctx| {
                                    let mut buffer = buffer_pool.lock().unwrap().pop().unwrap_or_default();
                                    let empty_state = SmilState::default();
                                    let ok = resmil::skia_renderer::render_tree_to_surface_with_state_into_bg(
                                        &mut ctx.surface,
                                        &tree,
                                        width,
                                        height,
                                        &empty_state,
                                        None,
                                        &mut buffer,
                                        bg_color,
                                    );
                                    if ok {
                                        Some(buffer)
                                    } else {
                                        buffer_pool.lock().unwrap().push(buffer);
                                        None
                                    }
                                },
                            )
                            .flatten();
                            stats.raster += raster_start.elapsed();
                            pixels
                        };

                        let data = match pixels_opt {
                            Some(pixels) => {
                                if cli.format == OutputFormat::Mp4 {
                                    pixels
                                } else {
                                    let png_start = Instant::now();
                                    let encoded = encode_rgba_to_png(&pixels, width, height);
                                    stats.png_encode += png_start.elapsed();
                                    buffer_pool.lock().unwrap().push(pixels);
                                    encoded
                                }
                            }
                            None => {
                                eprintln!("Frame {} skia render failed", frame);
                                Vec::new()
                            }
                        };
                        (frame_pos, frame, data, stats)
                    })
                    .collect();

                // Sort batch results by frame number to ensure sequential output
                frames.sort_by_key(|(frame_pos, _, _, _)| *frame_pos);

                // Stream each rendered frame immediately
                for (frame_pos, frame, data, frame_stats) in frames {
                    phase_stats.merge(frame_stats);
                    let should_cache = frame_pos == last_batch_pos && next_is_dup;
                    let cached_copy = if should_cache && !data.is_empty() {
                        Some(data.clone())
                    } else {
                        None
                    };

                    if !data.is_empty() {
                        if let Some(writer) = async_frame_writer.as_mut() {
                            writer.send_frame(data)?;
                        } else {
                            let output_start = Instant::now();
                            write_frame_output(&mut ffmpeg_process, &cli.output, frame, &data)?;
                            phase_stats.output_write += output_start.elapsed();
                        }
                    } else {
                        eprintln!("Frame {} render failed; substituting duplicate/blank", frame);
                        failed_frames += 1;
                        if let Some(writer) = async_frame_writer.as_mut() {
                            send_fallback_frame(writer, &last_rendered_frame, width, height);
                        } else {
                            write_fallback_frame(
                                &mut ffmpeg_process,
                                &cli.output,
                                frame,
                                &last_rendered_frame,
                                width,
                                height,
                                cli.format,
                            )?;
                        }
                    }

                    // Update last rendered frame only when upcoming duplicate needs it
                    last_rendered_frame = cached_copy;
                    print_progress(frame_pos as u32, output_frame_count);
                }
        }
        output_pos += batch_len;
    }
    eprintln!(
        "Frame dedup: {} unique frames rendered, {} duplicates reused",
        phase_stats.rendered_frames, phase_stats.reused_frames
    );
    print!("\rProgress: {}/{}", output_frame_count, output_frame_count);
    use std::io::Write;
    let _ = std::io::stdout().flush();

    if let Some(writer) = async_frame_writer.take() {
        phase_stats.output_write += writer.finish()?;
    }

    if let Some(mut p) = ffmpeg_process {
        let wait_start = Instant::now();
        let status = p.wait();
        phase_stats.ffmpeg_finalize += wait_start.elapsed();
        if let Some(handle) = ffmpeg_log_thread.take() {
            let _ = handle.join();
        }
        let status = status?;
        if !status.success() {
            let tail = ffmpeg_log
                .lock()
                .map(|q| q.iter().cloned().collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            return Err(format!("ffmpeg exited with {status}: {tail}").into());
        }
    }

    // Clear Rayon thread-local caches to prevent memory retention across benchmark runs
    rayon::broadcast(|_| {
        CPU_THREAD_TREE_CACHE.with(|cell| {
            cell.borrow_mut().take();
        });
    });

    eprintln!(
        "Phase totals: unique={} reused={} retained={} | xml={:.2?} parse={:.2?} raster={:.2?} png={:.2?} output={:.2?} ffmpeg_wait={:.2?}",
        phase_stats.rendered_frames,
        phase_stats.reused_frames,
        phase_stats.retained_frames,
        phase_stats.xml_mutation,
        phase_stats.usvg_parse,
        phase_stats.raster,
        phase_stats.png_encode,
        phase_stats.output_write,
        phase_stats.ffmpeg_finalize,
    );
    eprintln!("Render+encode: {:.2?}", render_start.elapsed());
    if failed_frames > 0 {
        return Err(format!(
            "{failed_frames} frame(s) failed to render (duplicate/blank frames substituted to preserve timing)"
        )
        .into());
    }
    println!("\nDone!");
    Ok(())
}

fn parse_timestamp_frame_indices(
    raw: &str,
    fps: f64,
) -> Result<Vec<u32>, Box<dyn std::error::Error>> {
    if !fps.is_finite() || fps <= 0.0 {
        return Err("fps must be positive when using --timestamps-ms".into());
    }

    let mut frames = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let timestamp_ms: f64 = trimmed.parse()?;
        if !timestamp_ms.is_finite() || timestamp_ms < 0.0 {
            return Err(format!("invalid timestamp: {trimmed}").into());
        }
        frames.push(((timestamp_ms / 1000.0) * fps).round() as u32);
    }

    if frames.is_empty() {
        return Err("--timestamps-ms requires at least one timestamp".into());
    }

    frames.sort_unstable();
    frames.dedup();
    Ok(frames)
}

/// Encode raw RGBA pixels to PNG (for skia renderer PNG output mode)
fn encode_rgba_to_png(pixels: &[u8], width: u32, height: u32) -> Vec<u8> {
    use skia_safe::{AlphaType, ColorType, Data, EncodedImageFormat, ImageInfo};
    let info = ImageInfo::new(
        (width as i32, height as i32),
        ColorType::RGBA8888,
        AlphaType::Premul,
        None,
    );
    let row_bytes = width as usize * 4;
    let data = Data::new_copy(pixels);
    if let Some(image) = skia_safe::images::raster_from_data(&info, data, row_bytes) {
        if let Some(encoded) = image.encode(None::<&mut skia_safe::gpu::DirectContext>, EncodedImageFormat::PNG, None) {
            return encoded.as_bytes().to_vec();
        }
    }
    Vec::new()
}

fn write_frame_output(
    ffmpeg_process: &mut Option<FfmpegChild>,
    output_dir: &Path,
    frame_number: u32,
    data: &[u8],
) -> std::io::Result<()> {
    if let Some(proc) = ffmpeg_process {
        use std::io::Write;
        if let Some(stdin) = proc.stdin.as_mut() {
            stdin.write_all(data)?;
        }
        Ok(())
    } else {
        fs::write(
            output_dir.join(format!("frame_{:05}.png", frame_number)),
            data,
        )
    }
}

fn blank_rgba(width: u32, height: u32) -> Vec<u8> {
    vec![0u8; (width as usize) * (height as usize) * 4]
}

/// Emit a substitute frame (duplicate of last good frame, else blank) so a
/// single render failure does not shift all subsequent MP4 timestamps.
fn send_fallback_frame(
    writer: &mut AsyncFrameWriter,
    last: &Option<Vec<u8>>,
    width: u32,
    height: u32,
) {
    if let Some(data) = last {
        let _ = writer.send_frame(data.clone());
    } else {
        let _ = writer.send_frame(blank_rgba(width, height));
    }
}

fn write_fallback_frame(
    ffmpeg_process: &mut Option<FfmpegChild>,
    output: &Path,
    frame: u32,
    last: &Option<Vec<u8>>,
    width: u32,
    height: u32,
    format: OutputFormat,
) -> std::io::Result<()> {
    if let Some(data) = last {
        write_frame_output(ffmpeg_process, output, frame, data)
    } else if format == OutputFormat::Mp4 {
        write_frame_output(ffmpeg_process, output, frame, &blank_rgba(width, height))
    } else {
        let png = encode_rgba_to_png(&blank_rgba(width, height), width, height);
        write_frame_output(ffmpeg_process, output, frame, &png)
    }
}

fn print_progress(frame_number: u32, frame_count: u32) {
    if (frame_number + 1).is_multiple_of(100) || frame_number == frame_count - 1 {
        print!("\rProgress: {}/{}", frame_number + 1, frame_count);
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
}
