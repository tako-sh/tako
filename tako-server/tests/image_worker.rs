use std::io::Cursor;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use image::{ImageBuffer, ImageFormat, Rgb};

const PNG_1X1_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=";
const GIF_32X16_TWO_FRAMES_BASE64: &str = "R0lGODlhIAAQAPAAAP8AAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQAAAAAACwAAAAAIAAQAAACFISPqcvtD6OctNqLs968+w+G4kgVACH5BAAAAAAALAAAAAAgABAAgAAA/wAAAAIUhI+py+0Po5y02ouz3rz7D4biSBUAOw==";

fn connect() -> (Child, UnixStream) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_tako-image-worker"))
        .arg(&path)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok((mut socket, _)) = listener.accept() {
            socket
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut ready = [0];
            socket.read_exact(&mut ready).unwrap();
            assert_eq!(&ready, b"R");
            return (child, socket);
        }
        assert!(child.try_wait().unwrap().is_none());
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("worker never connected");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn request_once(request: serde_json::Value) -> serde_json::Value {
    let (mut child, mut socket) = connect();
    write_worker_frame(&mut socket, request.to_string().as_bytes());
    let result = read_worker_frame(&mut socket);
    drop(socket);
    assert!(child.wait().unwrap().success());
    result
}

#[test]
fn image_worker_returns_protocol_errors() {
    let request = serde_json::json!({
        "source_base64": "bm90LWltYWdl",
        "source_content_type": "image/png",
        "format": "avif",
        "width": 16,
        "height": null,
        "fit": null,
        "crop": null,
        "quality": 75,
        "limits": {
            "max_source_bytes": 8388608,
            "max_image_width": 8000,
            "max_image_height": 8000,
            "max_decoded_pixels": 32000000
        }
    });

    let response = request_once(request);

    assert_eq!(
        response,
        serde_json::json!({
            "status": "error",
            "error": "unsupported_format"
        })
    );
}

#[test]
fn image_worker_transforms_valid_sources() {
    let request = serde_json::json!({
        "source_base64": PNG_1X1_BASE64,
        "source_content_type": "image/png",
        "format": "webp",
        "width": 16,
        "height": null,
        "fit": null,
        "crop": null,
        "quality": 75,
        "limits": {
            "max_source_bytes": 8388608,
            "max_image_width": 8000,
            "max_image_height": 8000,
            "max_decoded_pixels": 32000000
        }
    });

    let response = request_once(request);

    assert_eq!(response["status"], "ok");
    assert_eq!(response["format"], "webp");
    assert_eq!(response["width"], 1);
    assert_eq!(response["height"], 1);
    assert!(
        response["bytes_base64"]
            .as_str()
            .is_some_and(|value| value.starts_with("UklGR"))
    );
}

#[test]
fn image_worker_transforms_large_jpeg_sources() {
    let mut source = Cursor::new(Vec::new());
    let img = ImageBuffer::from_fn(1672, 941, |x, y| {
        Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8])
    });
    img.write_to(&mut source, ImageFormat::Jpeg)
        .expect("encode jpeg");

    let request = serde_json::json!({
        "source_base64": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, source.get_ref()),
        "source_content_type": "image/jpeg",
        "format": "webp",
        "width": 1200,
        "height": null,
        "fit": null,
        "crop": null,
        "quality": 75,
        "limits": {
            "max_source_bytes": 8388608,
            "max_image_width": 8000,
            "max_image_height": 8000,
            "max_decoded_pixels": 32000000
        }
    });

    let response = request_once(request);

    assert_eq!(response["status"], "ok");
    assert_eq!(response["format"], "webp");
    assert_eq!(response["width"], 1200);
    assert_eq!(response["height"], 675);
    assert!(
        response["bytes_base64"]
            .as_str()
            .is_some_and(|value| value.starts_with("UklGR"))
    );
}

#[test]
fn image_worker_transforms_animated_gif_sources() {
    let request = serde_json::json!({
        "source_base64": GIF_32X16_TWO_FRAMES_BASE64,
        "source_content_type": "image/gif",
        "format": "webp",
        "width": 16,
        "height": 16,
        "fit": "cover",
        "crop": "center",
        "quality": 75,
        "limits": {
            "max_source_bytes": 8388608,
            "max_image_width": 8000,
            "max_image_height": 8000,
            "max_decoded_pixels": 32000000
        }
    });

    let response = request_once(request);

    assert_eq!(response["status"], "ok");
    assert_eq!(response["format"], "webp");
    assert_eq!(response["width"], 16);
    assert_eq!(response["height"], 16);
    assert!(
        response["bytes_base64"]
            .as_str()
            .is_some_and(|value| value.starts_with("UklGR"))
    );
}

#[test]
fn image_worker_falls_back_to_webp_for_animated_gif_avif_requests() {
    let request = serde_json::json!({
        "source_base64": GIF_32X16_TWO_FRAMES_BASE64,
        "source_content_type": "image/gif",
        "format": "avif",
        "width": 16,
        "height": 16,
        "fit": "cover",
        "crop": "center",
        "quality": 75,
        "limits": {
            "max_source_bytes": 8388608,
            "max_image_width": 8000,
            "max_image_height": 8000,
            "max_decoded_pixels": 32000000
        }
    });

    let response = request_once(request);

    assert_eq!(response["status"], "ok");
    assert_eq!(response["format"], "webp");
    assert_eq!(response["width"], 16);
    assert_eq!(response["height"], 16);
    assert!(
        response["bytes_base64"]
            .as_str()
            .is_some_and(|value| value.starts_with("UklGR"))
    );
}

#[test]
fn image_worker_handles_multiple_framed_requests_in_one_process() {
    let invalid_request = serde_json::json!({
        "source_base64": "bm90LWltYWdl",
        "source_content_type": "image/png",
        "format": "webp",
        "width": 16,
        "height": null,
        "fit": null,
        "crop": null,
        "quality": 75,
        "limits": {
            "max_source_bytes": 8388608,
            "max_image_width": 8000,
            "max_image_height": 8000,
            "max_decoded_pixels": 32000000
        }
    });
    let valid_request = serde_json::json!({
        "source_base64": PNG_1X1_BASE64,
        "source_content_type": "image/png",
        "format": "webp",
        "width": 16,
        "height": null,
        "fit": null,
        "crop": null,
        "quality": 75,
        "limits": {
            "max_source_bytes": 8388608,
            "max_image_width": 8000,
            "max_image_height": 8000,
            "max_decoded_pixels": 32000000
        }
    });

    let (mut child, mut socket) = connect();
    write_worker_frame(&mut socket, invalid_request.to_string().as_bytes());
    let first_response = read_worker_frame(&mut socket);
    write_worker_frame(&mut socket, valid_request.to_string().as_bytes());
    let second_response = read_worker_frame(&mut socket);
    drop(socket);
    let status = child.wait().expect("wait for image worker");

    assert!(status.success());
    assert_eq!(first_response["status"], "error");
    assert_eq!(second_response["status"], "ok");
    assert_eq!(second_response["format"], "webp");
}

fn write_worker_frame(writer: &mut impl Write, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).expect("frame length");
    writer
        .write_all(&len.to_be_bytes())
        .expect("write frame length");
    writer.write_all(bytes).expect("write frame body");
    writer.flush().expect("flush frame");
}

fn read_worker_frame(mut reader: impl Read) -> serde_json::Value {
    let mut len = [0_u8; 4];
    reader.read_exact(&mut len).expect("read frame length");
    let mut body = vec![0_u8; u32::from_be_bytes(len) as usize];
    reader.read_exact(&mut body).expect("read frame body");
    serde_json::from_slice(&body).expect("worker JSON response")
}
