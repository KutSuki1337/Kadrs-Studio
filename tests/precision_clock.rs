use kadrs::{foundation::clock::FrameRate, precision_clock::grid};

#[test]
fn editor_rates_expose_the_smallest_common_step_without_rounding() {
    for (fps, frames, ms) in [
        (24, 3, 125),
        (25, 1, 40),
        (30, 3, 100),
        (50, 1, 20),
        (60, 3, 50),
        (120, 3, 25),
    ] {
        let rate = FrameRate::new(fps, 1).unwrap();
        let clock = grid(rate).unwrap();
        assert_eq!(clock.rate(), rate);
        assert_eq!(clock.step_frames(), frames);
        assert_eq!(clock.frames_to_ms(0).unwrap(), 0);
        assert_eq!(clock.ms_to_frames(0).unwrap(), 0);
        assert_eq!(clock.frames_delta_to_ms(0).unwrap(), 0);
        for at in 1..=12 {
            assert_eq!(clock.frames_to_ms(at * frames).unwrap(), at * ms);
            assert_eq!(clock.ms_to_frames(at * ms).unwrap(), at * frames);
            assert_eq!(
                clock.frames_delta_to_ms(-((at * frames) as i64)).unwrap(),
                -((at * ms) as i64)
            );
        }
        for f in 1..frames {
            assert!(clock.frames_to_ms(f).is_err());
            assert!(clock.frames_delta_to_ms(-(f as i64)).is_err());
        }
        for t in 1..ms {
            assert!(clock.ms_to_frames(t).is_err());
        }
    }
}

#[test]
fn fractional_30000_over_1001_does_not_turn_into_30fps() {
    let clock = grid(FrameRate::new(60_000, 2_002).unwrap()).unwrap();
    assert_eq!(clock.rate(), FrameRate::new(30_000, 1_001).unwrap());
    assert_eq!(clock.step_frames(), 30);
    assert_eq!(clock.frames_to_ms(30).unwrap(), 1_001);
    assert_eq!(clock.ms_to_frames(60_060).unwrap(), 1_800);
    assert_eq!(clock.frames_delta_to_ms(-1_800).unwrap(), -60_060);
    assert!(clock.ms_to_frames(1_000).is_err());
    assert!(clock.frames_to_ms(29).is_err());
    assert!(clock.frames_to_ms(31).is_err());
}

#[test]
fn exact_integer_quotients_and_signed_arithmetic_never_wrap() {
    let one_to_one = grid(FrameRate::new(1_000, 1).unwrap()).unwrap();
    assert_eq!(one_to_one.frames_to_ms(u64::MAX).unwrap(), u64::MAX);
    assert_eq!(one_to_one.ms_to_frames(u64::MAX).unwrap(), u64::MAX);
    assert_eq!(one_to_one.frames_delta_to_ms(i64::MIN).unwrap(), i64::MIN);
    assert_eq!(one_to_one.frames_delta_to_ms(i64::MAX).unwrap(), i64::MAX);

    let fast = grid(FrameRate::new(4_000, 1).unwrap()).unwrap();
    assert!(fast.ms_to_frames(u64::MAX).is_err());
    assert_eq!(fast.frames_to_ms(u64::MAX - 3).unwrap(), (u64::MAX - 3) / 4);

    let slow = grid(FrameRate::new(500, 1).unwrap()).unwrap();
    assert!(slow.frames_to_ms(u64::MAX).is_err());
    assert!(slow.frames_delta_to_ms(i64::MAX).is_err());
    assert!(slow.frames_delta_to_ms(i64::MIN).is_err());

    let extreme = grid(FrameRate::new(1, u32::MAX).unwrap()).unwrap();
    assert_eq!(
        extreme.frames_to_ms(1).unwrap(),
        1_000 * u64::from(u32::MAX)
    );
    assert!(extreme.frames_to_ms(u64::MAX).is_err());
}
