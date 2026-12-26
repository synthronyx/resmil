use clap::Parser;
use resmil::SmilTimeline;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "resmil-inspect")]
struct Cli {
    #[arg(value_name = "INPUT")]
    input: PathBuf,
    #[arg(long, value_name = "MS_LIST")]
    timestamps: String,
    #[arg(long, value_name = "OUTPUT")]
    json_out: Option<PathBuf>,
}

#[derive(Serialize)]
struct InspectionReport {
    svg: String,
    duration_ms: f64,
    inspections: Vec<resmil::timeline::TimelineInspection>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let raw_svg = fs::read_to_string(&cli.input)?;
    let svg = resmil::utils::prepare_svg_for_rendering(&raw_svg);
    let timeline = SmilTimeline::parse(&svg)?;
    let timestamps = parse_timestamps(&cli.timestamps)?;

    let report = InspectionReport {
        svg: cli.input.display().to_string(),
        duration_ms: timeline.duration_ms,
        inspections: timestamps
            .into_iter()
            .map(|t| timeline.inspect_time(t))
            .collect(),
    };

    let json = serde_json::to_string_pretty(&report)?;
    if let Some(out) = cli.json_out {
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(out, json)?;
    } else {
        println!("{}", json);
    }

    Ok(())
}

fn parse_timestamps(raw: &str) -> Result<Vec<f64>, Box<dyn std::error::Error>> {
    let values: Vec<f64> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::parse::<f64>)
        .collect::<Result<_, _>>()?;

    if values.is_empty() {
        return Err("--timestamps requires at least one ms value".into());
    }

    Ok(values)
}
