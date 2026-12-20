use crate::{Kind, MediaError as Error};
use core::time::Duration;
use fleet_kit::{
    AudioClip, AudioInfo, ExtractedMedia, Extraction, ImageDimensions, ImageSampling, MediaInfo,
    MediaOutput, TimedImage, VideoInfo,
};
use serde_json::Value;
use std::{path::Path, process::Stdio};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::Command,
};

const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_IMAGES: usize = 128;

fn sandbox(program: &str, file: &Path) -> Command {
    let bin = Path::new(option_env!("FLEET_MEDIA_BIN").unwrap_or("/usr/bin"));
    let mut command = Command::new(bin.join("prlimit"));
    command
        .env_clear()
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(["--as=1610612736", "--cpu=20", "--fsize=16777216", "--"])
        .arg(bin.join("bwrap"))
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--ro-bind-try",
            "/usr/lib",
            "/usr/lib",
            "--ro-bind-try",
            "/usr/lib64",
            "/usr/lib64",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--ro-bind",
        ])
        .arg(bin.join(program))
        .args(["/decoder", "--ro-bind"])
        .arg(file)
        .arg("/input");
    command
}

async fn read(pipe: impl AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>, Error> {
    let mut data = Vec::new();
    pipe.take(limit.saturating_add(1))
        .read_to_end(&mut data)
        .await
        .map_err(Error::io)?;
    if data.len() as u64 > limit {
        return Err(Error::limit());
    }
    Ok(data)
}

async fn run(mut command: Command) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let mut child = command.spawn().map_err(|error| Error {
        kind: Kind::Unavailable,
        message: "failed to start media sandbox with prlimit".into(),
        source: Some(Box::new(error)),
    })?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    tokio::time::timeout(Duration::from_secs(30), async {
        let (data, log, status) = tokio::try_join!(
            read(stdout, MAX_BYTES),
            read(stderr, 1024 * 1024),
            async { child.wait().await.map_err(Error::io) }
        )?;
        if !status.success() {
            if log.starts_with(b"bwrap:")
                || log.starts_with(b"prlimit:")
                || log.starts_with(b"/decoder:")
            {
                return Err(Error::new(
                    Kind::Unavailable,
                    "cannot start sandboxed FFmpeg; check Bubblewrap, ffmpeg, ffprobe and user namespaces",
                ));
            }
            // Bubblewrap reports a signal as 128 + its number (KILL, XCPU, XFSZ).
            if matches!(status.code(), None | Some(137 | 152 | 153)) {
                return Err(Error::limit());
            }
            return Err(Error::invalid());
        }
        Ok((data, log))
    })
    .await
    .map_err(|_| Error::limit())?
}

pub async fn inspect(file: &Path) -> Result<MediaInfo, Error> {
    let mut command = sandbox("ffprobe", file);
    command.args([
        "/decoder",
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov,mp3,wav",
        "-show_entries",
        "stream=codec_type,width,height,avg_frame_rate,channels,sample_rate:stream_side_data=rotation:format=duration",
        "-of",
        "json",
        "/input",
    ]);
    let (data, _) = run(command).await?;
    let info: Value = serde_json::from_slice(&data).map_err(|_| Error::invalid())?;
    let streams = info
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(Error::invalid)?;
    let duration = info
        .pointer("/format/duration")
        .and_then(Value::as_str)
        .and_then(|s| s.parse().ok())
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .filter(|d| !d.is_zero())
        .ok_or_else(Error::invalid)?;
    let number = |v: &Value| {
        v.as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(Error::invalid)
    };
    let video = if let Some(v) = streams.iter().find(|s| s["codec_type"] == "video") {
        let mut size = ImageDimensions {
            width: number(&v["width"])?,
            height: number(&v["height"])?,
        };
        if v["side_data_list"].as_array().is_some_and(|list| {
            list.iter().any(|d| {
                d["rotation"]
                    .as_i64()
                    .is_some_and(|rotation| rotation.unsigned_abs() % 180 == 90)
            })
        }) {
            core::mem::swap(&mut size.width, &mut size.height);
        }
        let fps = v["avg_frame_rate"]
            .as_str()
            .and_then(|s| s.split_once('/'))
            .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?))
            .filter(|fps| fps.is_finite() && *fps > 0.0);
        Some(VideoInfo { size, fps })
    } else {
        None
    };
    let audio = if let Some(a) = streams.iter().find(|s| s["codec_type"] == "audio") {
        Some(AudioInfo {
            sample_rate: a["sample_rate"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(Error::invalid)?,
            channels: number(&a["channels"])?,
        })
    } else {
        None
    };
    if video.is_none() && audio.is_none() {
        return Err(Error::invalid());
    }
    Ok(MediaInfo {
        duration,
        video,
        audio,
    })
}

fn filters(video: VideoInfo, sampling: ImageSampling, length: Duration) -> Result<String, Error> {
    use core::fmt::Write as _;
    let fps = sampling.fps;
    if !fps.is_finite() || fps <= 0.0 {
        return Err(Error::invalid());
    }
    if fps > 120.0 || fps * length.as_secs_f64() > 128.000_001 {
        return Err(Error::limit());
    }
    let mut filter = format!(
        "settb=AVTB,select='(isnan(prev_selected_t)+gte(t-prev_selected_t,1/{fps}))*lt(t,{})'",
        length.as_secs_f64()
    );
    let mut size = video.size;
    if let Some(crop) = sampling.crop {
        let (width, height) = (crop.size.width, crop.size.height);
        if width == 0
            || height == 0
            || crop.x.checked_add(width).is_none_or(|x| x > size.width)
            || crop.y.checked_add(height).is_none_or(|y| y > size.height)
        {
            return Err(Error::invalid());
        }
        write!(
            filter,
            ",crop={width}:{height}:{}:{}:exact=1",
            crop.x, crop.y
        )
        .expect("string");
        size = crop.size;
    }
    if let Some(target) = sampling.size {
        size = target;
        write!(filter, ",scale={}:{}", size.width, size.height).expect("string");
    }
    if size.width == 0 || size.height == 0 {
        return Err(Error::invalid());
    }
    if size.width > 8192
        || size.height > 8192
        || size.width.saturating_mul(size.height) > 16_777_216
    {
        return Err(Error::limit());
    }
    filter.push_str(",showinfo=checksum=0");
    Ok(filter)
}

fn audio_output(
    command: &mut Command,
    directory: &Path,
    info: MediaInfo,
    length: Duration,
) -> Result<tempfile::TempPath, Error> {
    if info.audio.is_none() {
        return Err(Error::invalid());
    }
    if length > Duration::from_secs(300) {
        return Err(Error::limit());
    }
    let path = tempfile::NamedTempFile::new_in(directory)
        .map_err(Error::cache)?
        .into_temp_path();
    command.arg("--bind").arg(&path).arg("/clip.wav");
    Ok(path)
}

pub async fn extract(
    file: &Path,
    directory: &Path,
    info: MediaInfo,
    request: Extraction,
) -> Result<ExtractedMedia, Error> {
    let start = request.start;
    let length = request
        .end
        .min(info.duration)
        .checked_sub(start)
        .filter(|d| !d.is_zero())
        .ok_or_else(Error::invalid)?;
    let (sampling, audio) = match request.output {
        MediaOutput::Images(s) => (Some(s), false),
        MediaOutput::Audio => (None, true),
        MediaOutput::ImagesAndAudio(s) => (Some(s), true),
    };
    let mut command = sandbox("ffmpeg", file);
    let wav = audio
        .then(|| audio_output(&mut command, directory, info, length))
        .transpose()?;
    command.args([
        "/decoder",
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-y",
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov,mp3,wav",
    ]);
    if !audio && start.is_zero() && sampling.is_some_and(|sampling| sampling.fps <= 0.1) {
        command.args(["-skip_frame", "nokey"]);
    }
    command.args([
        "-ss",
        &format!("{:.6}", start.as_secs_f64()),
        "-t",
        &format!("{:.6}", length.as_secs_f64()),
        "-i",
        "/input",
    ]);
    if let Some(sampling) = sampling {
        let filter = filters(info.video.ok_or_else(Error::invalid)?, sampling, length)?;
        command.args([
            "-map",
            "0:v:0",
            "-vf",
            &filter,
            "-fps_mode",
            "passthrough",
            "-threads",
            "1",
            "-c:v",
            "mjpeg",
            "-flags",
            "+bitexact",
            "-q:v",
            "4",
            "-frames:v",
            "128",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
    }
    if audio {
        command.args([
            "-map",
            "0:a:0",
            "-map_metadata",
            "-1",
            "-ar",
            "24000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            "-fflags",
            "+bitexact",
            "/clip.wav",
        ]);
    }
    let (data, log) = run(command).await?;
    let images = if sampling.is_some() {
        images(&data, &log, start, request.end.min(info.duration))?
    } else {
        Vec::new()
    };
    let audio = if let Some(wav) = wav {
        Some(clip(&wav, start).await?)
    } else {
        None
    };
    Ok(ExtractedMedia { images, audio })
}

async fn clip(path: &Path, start: Duration) -> Result<AudioClip, Error> {
    let bytes = tokio::fs::read(path).await.map_err(Error::io)?;
    if bytes.len() <= 80 {
        return Err(Error::invalid());
    }
    Ok(AudioClip { start, bytes })
}

fn images(
    mut data: &[u8],
    log: &[u8],
    start: Duration,
    end: Duration,
) -> Result<Vec<TimedImage>, Error> {
    let mut images = Vec::new();
    for line in String::from_utf8_lossy(log)
        .lines()
        .filter(|line| line.starts_with("[Parsed_showinfo_"))
    {
        let Some((_, pts)) = line.split_once(" pts:") else {
            continue;
        };
        let micros = pts
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(Error::invalid)?;
        let timestamp = start
            .checked_add(Duration::from_micros(micros))
            .ok_or_else(Error::invalid)?;
        if timestamp >= end
            || images
                .last()
                .is_some_and(|i: &TimedImage| i.timestamp >= timestamp)
            || !data.starts_with(&[0xff, 0xd8])
            || images.len() >= MAX_IMAGES
        {
            return Err(Error::invalid());
        }
        let pos = data
            .windows(2)
            .position(|w| w == [0xff, 0xd9])
            .ok_or_else(Error::invalid)?;
        let (jpeg, rest) = data.split_at(pos.saturating_add(2));
        images.push(TimedImage {
            timestamp,
            bytes: jpeg.to_vec(),
        });
        data = rest;
    }
    if images.is_empty() || !data.is_empty() {
        return Err(Error::invalid());
    }
    Ok(images)
}
