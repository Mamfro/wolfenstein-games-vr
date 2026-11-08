use super::*;

#[test]
fn the_decal_uniform_sets_are_sorted_as_the_programs_names_are_compared() {
    for set in DECAL_UNIFORMS {
        let mut sorted = set.to_vec();
        sorted.sort();
        assert_eq!(sorted, set.to_vec());
    }
}

#[test]
fn only_rows_the_left_eye_drew_with_are_the_left_eyes() {
    let left: Rows = [[1.0, 0.0, 0.0, 2.0], [0.0, 1.0, 0.0, 3.0], [0.0, 0.0, 1.0, 4.0], [0.0, 0.0, 0.5, 1.0]];
    let mut other = left;
    other[3][3] = f32::from_bits(1.0f32.to_bits() + 1);
    assert!(drawn_left(&[left], &left));
    assert!(!drawn_left(&[left], &other), "a decal only the right eye saw keeps the engine's rows");
    assert!(!drawn_left(&[], &left));
}

#[test]
fn a_right_pass_upload_of_the_left_eyes_rows_goes_on_as_the_right_eyes() {
    let left: Rows = [[0.02, 0.0, 0.0, -1.0], [0.0, 0.02, 0.0, -1.0], [0.0, 0.0, 0.0, -1.0], [0.0, 0.0, -0.5, 0.5]];
    let e: Rows = [[1.0, 0.0, 0.0, 0.1], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
    let mut state = State { pass: 2, left: vec![left], matrix: Some(e), ..State::default() };
    state.programs.insert(7, Some(Decal { at: 12, engine: [[0.0; 4]; 4], seen: [false; 4], given: false }));
    *STATE.locked() = Some(state);
    // The whole `_fa_` array (rows 0 to 6) from location 10: the rows are 2 to 5 of it.
    let mut values = [9.0f32; 7 * 4];
    for (row, r) in left.iter().enumerate() {
        values[(2 + row) * 4..(3 + row) * 4].copy_from_slice(r);
    }
    let out = uploaded(7, 10, 7, values.as_ptr()).expect("made the right eye's");
    let right = eye_matrix::right_unprojection(&e, &left).unwrap();
    for (row, r) in right.iter().enumerate() {
        assert_eq!(&out[(2 + row) * 4..(3 + row) * 4], r);
    }
    assert_eq!(&out[..8], &values[..8], "the other rows go on as given");
    let state = STATE.locked().take().unwrap();
    assert!(state.programs[&7].as_ref().unwrap().given);
    assert_eq!(state.counts.carried, 1);
}
