use std::time::Instant;
use uu_media::gpu_pipeline::DesktopStreamPipeline;
use uu_media::mf_codec::MfH264Decoder;
use uu_proto::VideoCodec;

fn main() {
    let t0 = Instant::now();
    let mut pipe =
        DesktopStreamPipeline::new(VideoCodec::H264, 144, 35_000_000).expect("pipeline init");
    println!(
        "Pipeline init: {:.2}ms | codec={:?} | backend={:?} | zero_copy_gpu={}",
        t0.elapsed().as_secs_f64() * 1000.0,
        pipe.codec(),
        pipe.backend(),
        pipe.is_zero_copy_gpu()
    );

    let mut dec = MfH264Decoder::new().expect("decoder init");
    println!("MfH264Decoder ready");

    let mut got = 0usize;
    let mut enc_ms_sum = 0.0;
    let mut dec_ms_sum = 0.0;
    let mut bytes_sum = 0usize;
    let mut decoded_ok = 0usize;
    let bench_start = Instant::now();

    // Run up to 120 attempts (or 60 encoded frames) within 5 seconds.
    for i in 0..120 {
        if got >= 60 || bench_start.elapsed().as_secs() >= 5 {
            break;
        }
        let te = Instant::now();
        match pipe.capture_and_encode() {
            Ok(Some(frame)) => {
                let enc_ms = te.elapsed().as_secs_f64() * 1000.0;
                let td = Instant::now();
                let dec_res = dec.decode_to_nv12(frame.width, frame.height, &frame.data);
                let dec_ms = td.elapsed().as_secs_f64() * 1000.0;
                let got_nv12 = matches!(&dec_res, Ok(Some((buf, _, _, _))) if buf.iter().any(|&b| b != 0));
                if got_nv12 {
                    decoded_ok += 1;
                }
                if got < 5 || got == 29 || got == 59 {
                    println!(
                        "frame #{}: {}x{} backend={:?} cap+enc={:.2}ms ({} KB, kf={}) dec_nv12={:.2}ms ok={}",
                        i,
                        frame.width,
                        frame.height,
                        frame.backend,
                        enc_ms,
                        frame.data.len() / 1024,
                        frame.keyframe,
                        dec_ms,
                        got_nv12
                    );
                }
                enc_ms_sum += enc_ms;
                dec_ms_sum += dec_ms;
                bytes_sum += frame.data.len();
                got += 1;
            }
            Ok(None) => {
                // Static desktop timeout (DXGI returns None when screen didn't change)
            }
            Err(e) => {
                println!("frame #{i}: ERR: {e:?}");
                break;
            }
        }
    }

    if got > 0 {
        println!(
            "SUMMARY ({got} frames, decoded_ok={decoded_ok}): avg cap+enc={:.2}ms | avg dec_nv12={:.2}ms | avg size={:.1} KB | max theoretical FPS={:.0} | zero_copy_gpu={}",
            enc_ms_sum / got as f64,
            dec_ms_sum / got as f64,
            (bytes_sum as f64 / got as f64) / 1024.0,
            1000.0 / (enc_ms_sum / got as f64).max(0.1),
            pipe.is_zero_copy_gpu()
        );
    } else {
        println!("No desktop frames changed during 5s window (DXGI zero-idle works!).");
    }
}
