use jpeg_encoder::{DctBackend, Encoder};

#[test]
fn optimized_huffman_includes_dc_symbols_after_a_restart() {
    // Four constant blocks give DC values 8, 16, 24, 0 at quality 100. Without
    // resetting the predictor at the restart, frequency collection sees
    // categories 4, 4, 4, 5. The actual fourth block requires category 0.
    let pixels: Vec<u8> = (0..8)
        .flat_map(|_| [129, 130, 131, 128].into_iter().flat_map(|value| [value; 8]))
        .collect();
    for progressive in [false, true] {
        let mut output = Vec::new();
        let mut encoder = Encoder::new(&mut output, 100);
        encoder.set_progressive(progressive);
        encoder.set_optimized_huffman_tables(true);
        encoder.set_restart_interval(3);
        encoder
            .encode(&pixels, 32, 8, jpeg_encoder::ColorType::Luma)
            .unwrap();
        assert!(output.windows(2).any(|bytes| bytes == [0xff, 0xd0]));
        let decoded = jpeg_decoder::Decoder::new(output.as_slice())
            .decode()
            .unwrap();
        assert_eq!(decoded, pixels, "progressive={progressive}");
    }
}

#[test]
fn full_jpeg_matches_upstream_or_corrected_restart_reference_across_formats_and_modes() {
    let mut seed = 0x1234abcd_u32;
    for (width, height) in [(1, 1), (7, 9), (31, 17), (128, 64)] {
        for channels in [1, 3, 4] {
            let pixels: Vec<u8> = (0..usize::from(width) * usize::from(height) * channels)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed as u8
                })
                .collect();
            for quality in [1, 20, 50, 81, 95, 100] {
                for (progressive, optimize, subsample, restart_interval) in [
                    (false, false, false, 3),
                    (false, true, true, 0),
                    (false, true, true, 3),
                    (true, false, true, 3),
                    (true, true, true, 0),
                    (true, true, true, 3),
                ] {
                    let encode_local = |backend| {
                        let mut out = Vec::new();
                        let mut encoder = Encoder::new(&mut out, quality);
                        encoder.set_dct_backend(backend);
                        encoder.set_progressive(progressive);
                        encoder.set_optimized_huffman_tables(optimize);
                        encoder.set_restart_interval(restart_interval);
                        if !subsample {
                            encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_1_1);
                        }
                        let color = match channels {
                            1 => jpeg_encoder::ColorType::Luma,
                            3 => jpeg_encoder::ColorType::Rgb,
                            _ => jpeg_encoder::ColorType::Rgba,
                        };
                        encoder.encode(&pixels, width, height, color).unwrap();
                        out
                    };

                    // Upstream 0.6.1 omits restart resets when collecting DC
                    // frequencies, so optimized tables may lack emitted codes.
                    // Compare corrected output to its standard-table pixels;
                    // unaffected modes still require exact upstream bytes.
                    let corrected_restart = optimize && restart_interval > 0;
                    let mut upstream = Vec::new();
                    let mut encoder = jpeg_encoder_upstream::Encoder::new(&mut upstream, quality);
                    encoder.set_progressive(progressive);
                    encoder.set_optimized_huffman_tables(optimize && !corrected_restart);
                    encoder.set_restart_interval(restart_interval);
                    if !subsample {
                        encoder.set_sampling_factor(jpeg_encoder_upstream::SamplingFactor::F_1_1);
                    }
                    let color = match channels {
                        1 => jpeg_encoder_upstream::ColorType::Luma,
                        3 => jpeg_encoder_upstream::ColorType::Rgb,
                        _ => jpeg_encoder_upstream::ColorType::Rgba,
                    };
                    encoder.encode(&pixels, width, height, color).unwrap();

                    let reference = if corrected_restart {
                        let reference = encode_local(DctBackend::Reference);
                        let expected_pixels = jpeg_decoder::Decoder::new(upstream.as_slice())
                            .decode()
                            .unwrap();
                        let actual_pixels = jpeg_decoder::Decoder::new(reference.as_slice())
                            .decode()
                            .unwrap();
                        assert!(
                            actual_pixels == expected_pixels,
                            "decoded pixels: {width}x{height} channels={channels} quality={quality} progressive={progressive} restart={restart_interval}"
                        );
                        reference
                    } else {
                        upstream
                    };

                    for backend in [
                        DctBackend::Auto,
                        DctBackend::FusedLoad,
                        DctBackend::Reference,
                        DctBackend::Neon,
                        DctBackend::NeonFlat,
                        DctBackend::NeonQuant,
                        DctBackend::NeonFlatQuant,
                        DctBackend::FusedFlatQuant,
                    ] {
                        assert!(
                            encode_local(backend) == reference,
                            "JPEG bytes: {width}x{height} channels={channels} quality={quality} backend={backend:?} progressive={progressive} optimize={optimize} restart={restart_interval}"
                        );
                    }
                }
            }
        }
    }
}
