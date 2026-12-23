use super::SpeechOnset;

const ONSET: usize = SpeechOnset::ONSET;
const GAP: usize = SpeechOnset::MAX_GAP;
const W: usize = SpeechOnset::WINDOW;
const PREROLL: usize = SpeechOnset::PREROLL;

#[test]
fn slow_and_rapid_counting_words_trigger_the_gate() {
    // Recorded counting words credited 130-280 ms each, separated by
    // pauses longer than the old 40 ms limit.
    for word in [2_080, 2_400, 4_480] {
        for pause in [640, 7_200] {
            let mut gate = SpeechOnset::default();
            assert!(gate.push(vec![12; PREROLL]).is_none());
            let pcm = [vec![800; word], vec![0; pause]].concat();
            let captured = gate.push(pcm.clone()).expect("word should start a turn");
            assert!(captured.ends_with(&pcm), "{word} then {pause}");
        }
    }
}

#[test]
fn words_shorter_than_the_old_gate_accumulate_across_a_natural_pause() {
    let mut gate = SpeechOnset::default();
    let pcm = [vec![600; ONSET / 2], vec![0; 800], vec![600; ONSET / 2]].concat();
    assert_eq!(gate.push(pcm.clone()), Some(pcm));
}

#[test]
fn repeated_utterances_and_their_dips_do_not_raise_the_floor() {
    let mut gate = SpeechOnset::default();
    assert!(gate.push(vec![140; 16_000]).is_none());
    let floor = gate.floor;
    for _ in 0..4 {
        let utterance = [vec![600; ONSET / 2], vec![270; W * 4], vec![450; ONSET / 2]].concat();
        assert!(gate.push(utterance).is_some());
        assert_eq!(gate.floor, floor);
    }
}

#[test]
fn quiet_syllables_keep_short_dips_without_counting_them_as_voice() {
    let mut gate = SpeechOnset::default();
    assert!(gate.push(vec![47; 5_127]).is_none());
    let utterance = [
        vec![450; 480],
        vec![80; 320],
        vec![600; 480],
        vec![55; 640],
        vec![500; ONSET - 480 - 480 - 1],
    ]
    .concat();
    for chunk in utterance.chunks(237) {
        assert!(gate.push(chunk.to_vec()).is_none());
    }
    let tail = vec![500, 17, 25];
    let pcm = gate.push(tail.clone()).expect("one onset of speech");
    assert_eq!(pcm, [vec![47; PREROLL], utterance, tail].concat());
}

#[test]
fn a_valley_at_onset_preserves_the_full_pre_roll_and_packet_tail() {
    let mut gate = SpeechOnset::default();
    let pcm = [vec![7; PREROLL], vec![600; ONSET - 1], vec![0, 600, 19]].concat();
    let captured = gate.push(pcm.clone()).unwrap();
    assert_eq!(captured, pcm);
}

#[test]
fn a_pause_longer_than_max_gap_breaks_the_run() {
    let mut gate = SpeechOnset::default();
    let candidate = ONSET - W;
    let pause = GAP + W + 1;
    assert!(gate.push(vec![20; PREROLL]).is_none());
    assert!(gate.push(vec![550; candidate]).is_none());
    assert!(gate.push(vec![20; pause]).is_none());
    assert_eq!(gate.voiced, 0);
    let fresh = vec![450; ONSET];
    let captured = gate.push(fresh.clone()).expect("a fresh run");
    assert_eq!(
        captured,
        [
            vec![20; PREROLL - candidate - pause],
            vec![550; candidate],
            vec![20; pause],
            fresh,
        ]
        .concat()
    );
}

#[test]
fn a_mixed_window_neither_shortens_a_long_gap_nor_erases_a_quiet_syllable() {
    for level in [300, 4000] {
        for first in [640, 641, 720, 799] {
            let mut gate = SpeechOnset::default();
            let separated = [vec![level; first], vec![0; GAP + W + 1], vec![level; first]].concat();
            assert!(
                gate.push(separated).is_none(),
                "{level}: {first} then long gap"
            );

            let mut gate = SpeechOnset::default();
            let needed = ONSET - first;
            let needed = needed + usize::from(needed % W == 1);
            let speech = [vec![level; first], vec![0; GAP], vec![level; needed]].concat();
            assert_eq!(
                gate.push(speech.clone()),
                Some(speech),
                "{level}: {first} then max-gap quiet syllable"
            );
        }
    }
}

#[test]
fn single_peaks_separated_by_a_pause_do_not_complete_onset() {
    for gap in [GAP / 2, GAP] {
        let mut gate = SpeechOnset::default();
        let pcm = [
            vec![600; ONSET - W],
            vec![0; W / 2],
            vec![600],
            vec![0; gap],
            vec![i16::MIN],
            vec![0; W - 1],
            vec![600],
        ]
        .concat();
        assert!(gate.push(pcm).is_none(), "{gap}");
    }
}

#[test]
fn loud_partial_tail_is_retained_across_a_max_gap_pause() {
    for level in [4000, i16::MAX] {
        let mut gate = SpeechOnset::default();
        let pcm = [vec![level; ONSET - 1], vec![0; GAP], vec![level; 2]].concat();
        assert_eq!(gate.push(pcm.clone()), Some(pcm));
    }
}

#[test]
fn quiet_gaps_at_max_gap_boundary_use_sample_boundaries() {
    for level in [300, 4000] {
        for first in [640, 641, 720, 799] {
            for gap in [GAP - 1, GAP, GAP + 1] {
                let mut gate = SpeechOnset::default();
                let needed = if gap <= GAP { ONSET - first } else { ONSET };
                // With a one-sample remainder the last window needs a second hit.
                let needed = needed + usize::from(needed % W == 1);
                let pcm = [vec![level; first], vec![0; gap], vec![level; needed]].concat();
                for chunk in pcm[..pcm.len() - 1].chunks(137) {
                    assert!(
                        gate.push(chunk.to_vec()).is_none(),
                        "{level}: {first} then {gap} quiet"
                    );
                }
                assert!(
                    gate.push(vec![level]).as_ref() == Some(&pcm),
                    "{level}: {first} then {gap} quiet"
                );
            }
        }
    }
}

#[test]
fn a_single_final_hit_cannot_trigger_on_the_following_silence() {
    let mut gate = SpeechOnset::default();
    let pcm = [vec![600; 799], vec![0; GAP], vec![600; 801]].concat();
    assert!(gate.push(pcm).is_none());
    assert_eq!((gate.voiced, gate.window.hits), (ONSET - 1, 1));
    assert!(gate.push(vec![0; W]).is_none());
}

#[test]
fn opening_partial_window_preserves_the_exact_pause_length() {
    let mut gate = SpeechOnset::default();
    assert!(
        gate.push(
            [
                vec![4000; W / 2],
                vec![0; GAP + W + 1],
                vec![4000; ONSET - W],
            ]
            .concat()
        )
        .is_none()
    );
    let mut gate = SpeechOnset::default();
    let pcm = [vec![4000; W / 2], vec![0; GAP], vec![4000; ONSET - W / 2]].concat();
    assert_eq!(gate.push(pcm.clone()), Some(pcm));
    let mut gate = SpeechOnset::default();
    assert!(
        gate.push([vec![4000; W / 2], vec![0; W / 2], vec![4000]].concat())
            .is_none()
    );
    assert_eq!((gate.voiced, gate.window.samples), (160, 1));
}

#[test]
fn short_voiced_syllable_separates_two_max_gap_pauses() {
    let pcm = [
        vec![600; ONSET / 2],
        vec![0; GAP],
        vec![600; W / 2],
        vec![0; GAP],
        vec![600; ONSET - ONSET / 2 - W / 2],
    ]
    .concat();
    assert_eq!(SpeechOnset::default().push(pcm.clone()), Some(pcm));
}

#[test]
fn isolated_spikes_do_not_extend_the_next_utterance() {
    // Even a full-scale impulse can exceed the RMS threshold on its own.
    for peak in [1_000, i16::MIN] {
        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![peak]).is_none());
        assert!(gate.push(vec![0; W - 1]).is_none());
        assert_eq!((gate.voiced, gate.active_span, gate.gap), (0, 0, 0));
        assert!(gate.push(vec![600; ONSET - 1]).is_none());
        assert!(gate.push(vec![600]).is_some());
    }
}

#[test]
fn a_full_scale_impulse_cannot_complete_a_sustained_utterance() {
    for peak in [i16::MAX, i16::MIN] {
        for quiet in [W - 1, W, 2 * W, GAP - 1, GAP, GAP + 1] {
            let mut candidate = SpeechOnset::default();
            assert!(candidate.push(vec![600; ONSET - W]).is_none());
            assert!(candidate.push(vec![peak]).is_none());
            assert!(candidate.push(vec![0; quiet]).is_none());
            assert!(
                candidate.push(vec![600; W - 1]).is_none(),
                "{peak} then {quiet}"
            );
        }
    }
    let impulse = [vec![i16::MIN], vec![0; W - 1]].concat();
    let mut gate = SpeechOnset::default();
    assert!(gate.push(vec![600; ONSET - W]).is_none());
    assert!(gate.push(impulse.clone()).is_none());
    assert!(gate.push(vec![600; W - 1]).is_none());
    assert!(gate.push(vec![600]).is_some());

    let mut gate = SpeechOnset::default();
    assert!(gate.push(vec![600; ONSET - W]).is_none());
    assert!(gate.push(impulse.repeat(32)).is_none());
    assert!(gate.push(vec![600; ONSET - 1]).is_none());
    assert!(gate.push(vec![600]).is_some());
}

#[test]
fn a_zero_crossing_at_a_window_edge_is_still_part_of_the_waveform() {
    let mut gate = SpeechOnset::default();
    let speech: Vec<_> = (0..ONSET)
        .map(|i| (600.0 * (std::f64::consts::TAU * i as f64 / 128.0).cos()) as i16)
        .collect();
    assert_eq!(gate.push(speech.clone()), Some(speech));
}

#[test]
fn a_single_peak_during_a_dip_neither_counts_as_voice_nor_restarts_the_gap() {
    for offset in [0, 79, 159] {
        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![600; ONSET - W]).is_none());
        assert!(gate.push(vec![0; 800]).is_none());
        let mut impulse = vec![0; W];
        impulse[offset] = i16::MIN;
        assert!(gate.push(impulse).is_none());
        assert!(gate.push(vec![0; 800]).is_none());
        assert_eq!(gate.voiced, 0);
        assert!(gate.push(vec![600; ONSET - 1]).is_none());
        assert!(gate.push(vec![600]).is_some());
    }
}

#[test]
fn steady_ambient_noise_and_a_step_up_stay_quiet() {
    let mut gate = SpeechOnset::default();
    // The peaks cross the instantaneous threshold, but each full window
    // measures about 188 RMS before the step and 501 RMS afterwards.
    for peak in [420, 1_120] {
        let noise = [peak, 0, 0, 0, 0, -peak, 0, 0, 0, 0].repeat(1_600);
        assert!(gate.push(noise).is_none());
    }
    assert_eq!(gate.floor, 360.0);
    assert!(gate.push(vec![1_100; ONSET]).is_some());
}
