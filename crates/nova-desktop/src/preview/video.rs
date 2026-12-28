//! Windows WebView2 cannot decode some Matroska tracks. Give only the
//! built-in video page a local H.264/AAC stream from its existing byte gate.
use super::Session;
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    os::windows::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::Mutex,
};

#[derive(Default)]
pub(super) struct Decoder(Mutex<Option<Child>>);

fn stop(child: &mut Option<Child>) {
    if let Some(mut child) = child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Decoder {
    pub(super) fn close(&self) {
        stop(&mut self.0.lock().unwrap());
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        stop(self.0.get_mut().unwrap());
    }
}

impl Session {
    pub(super) fn can_convert(&self) -> bool {
        self.single
            && self.is_built_in()
            && self.handler.name() == "Video"
            && self.title.to_ascii_lowercase().ends_with(".mkv")
            && !self.is_listening()
    }

    pub(super) fn convert(&self, url: &str, query: &str, socket: &mut TcpStream) -> io::Result<()> {
        let probe = query == "info";
        let second = if probe { 0 } else { query.parse::<u32>().map_err(|_| io::ErrorKind::InvalidInput)? };
        // Never search the working directory. The page provides no program,
        // input URL, filesystem path, codec or command-line switches.
        let path = std::env::var_os("PATH").ok_or(io::ErrorKind::NotFound)?;
        let dir = std::env::split_paths(&path)
            .find(|p| p.is_absolute() && p.join("ffmpeg.exe").is_file() && p.join("ffprobe.exe").is_file())
            .ok_or(io::ErrorKind::NotFound)?;
        #[cfg(test)]
        eprintln!("MKV compatibility request {query}");
        let mut command = Command::new(dir.join(if probe { "ffprobe.exe" } else { "ffmpeg.exe" }));
        command
            .current_dir(&dir)
            .creation_flags(0x08000000)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_remove("FFREPORT")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env("no_proxy", "*")
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "http,tcp",
                "-rw_timeout",
                "45000000",
                "-analyzeduration",
                "2000000",
                "-probesize",
                "4194304",
                "-f",
                "matroska",
            ]);
        if probe {
            command.args(["-show_entries", "format=duration:stream=codec_type", "-of", "json", "-i", url]);
        } else {
            // Only the preview is scaled. Keep the decoder and encoder
            // bounded so that they can run alongside an active transfer.
            let scale = "scale=w='min(1280,iw)':h='min(720,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2,format=yuv420p";
            command
                .args(["-nostdin", "-threads", "3", "-filter_threads", "2", "-ss", &second.to_string(), "-i", url])
                .args(["-map", "0:V:0", "-map", "0:a:0?", "-map_metadata", "-1", "-map_chapters", "-1"])
                .args([
                    "-vf",
                    scale,
                    "-threads",
                    "3",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-crf",
                    "22",
                    "-g",
                    "30",
                ])
                .args(["-c:a", "aac", "-ac", "2", "-ar", "48000", "-f", "mp4"])
                .args([
                    "-movflags",
                    "frag_keyframe+empty_moov+default_base_moof",
                    "-frag_duration",
                    "500000",
                    "pipe:1",
                ]);
        }
        let (id, mut output) = {
            let mut slot = self.decoder.0.lock().unwrap();
            if self.is_closed() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            stop(&mut slot);
            let child = slot.insert(command.spawn()?);
            (child.id(), child.stdout.take().unwrap())
        };
        let result = (|| {
            let kind = if probe { "application/json" } else { "video/mp4" };
            // The player can pause consumption for longer than the HTTP
            // idle timeout. Closing the session stops the decoder.
            socket.set_write_timeout(None)?;
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; sandbox\r\nCross-Origin-Resource-Policy: same-origin\r\n\r\n")?;
            let mut buf = vec![0; 65536];
            loop {
                let n = output.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                socket.write_all(&buf[..n])?;
            }
            Ok(())
        })();
        let mut slot = self.decoder.0.lock().unwrap();
        if slot.as_ref().is_some_and(|p| p.id() == id) {
            stop(&mut slot);
        }
        result
    }
}
