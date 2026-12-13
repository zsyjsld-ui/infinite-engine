use super::*;
use crate::bundle::{encode_with_packing, visit_coalesced_subframes, RecordPacking::*};

fn combat() -> (Layout, Vec<u8>) {
    let mut b = vec![0];
    for i in 1..=40 {
        for n in [1, i % 3, 5, 257, 1, 255 + i, 2, 50, 128 + i] {
            put_var_u32(&mut b, n);
        }
    }
    for i in 1..=40 {
        if i == 1 { b.extend_from_slice(&[0, 50]); } else { b.push(4); }
        for n in [i, i % 3, 255 + i, 2, 128 + i] { put_var_u32(&mut b, n); }
    }
    // A different duration cannot reuse the corresponding state entry.
    for n in [4, 2, 2, 257, 2, 555] { put_var_u32(&mut b, n); }
    (Layout::Combat(40, 41), b)
}

fn components() -> (Layout, Vec<u8>) {
    let mut b = Vec::new();
    for i in 0..48 {
        b.extend_from_slice(&[i, 1, 2, 3, 1, 2, 3, 0, 0, 0, 0, 0, i, 1]);
        b.extend_from_slice(&[i, 1, 3, 2, 0]);
        b.extend_from_slice(&[i, 1, 4, 1, 2, 1, 1, 0, 0, 0, 0, 0, i]);
    }
    (Layout::Components(144), b)
}

#[test]
fn packet_local_references_are_exact_and_truncation_never_reuses_history() {
    for (layout, body) in [combat(), components()] {
        let mut packed = Vec::new();
        encode(layout, &body, &mut packed).unwrap();
        assert!(packed.len() < body.len());
        let mut bytes = Vec::new();
        decode(layout, &packed, &mut bytes, body.len()).unwrap();
        assert_eq!(body, bytes);
        for end in 0..packed.len() {
            bytes.clear();
            assert!(decode(layout, &packed[..end], &mut bytes, body.len()).is_err());
        }
        for bad in [0, 1, body.len() - 1, body.len() + 1] {
            assert!(decode(layout, &packed, &mut vec![], bad).is_err());
        }
        packed.push(0);
        assert!(decode(layout, &packed, &mut vec![], body.len()).is_err());
    }
}

#[test]
fn bad_references_masks_and_offsets_are_rejected() {
    for invalid in [
        &[0, 7][..],                         // no matching windup
        &[0, 3],                             // reserved operation
        &[0, 6 | (15 << 3), 0, 1, 1],       // negative target
        &[0, 6 | (17 << 3), 255, 255, 255, 255, 15, 1, 1],
    ] {
        assert!(decode(Layout::Combat(0, 1), invalid, &mut vec![], 64).is_err());
    }
    for invalid in [
        &[33][..],                           // no previous component
        &[4, 1, 2, 3, 4, 0, 32, 128, 5],    // changed column beyond previous length
        &[4, 1, 2, 3, 4, 0, 97],            // wrong operation
    ] {
        assert!(decode(Layout::Components(2), invalid, &mut vec![], 10).is_err());
    }
    let mut out = vec![];
    assert!(encode(Layout::Combat(1, 0), &[0, 129, 0, 0, 4, 0], &mut out).is_err());
}

#[test]
fn v1_remains_available_for_regular_runs_and_unrecognized_layouts() {
    let mut frame = vec![0; 40];
    frame[..3].copy_from_slice(b"IC\x09");
    frame[4] = 7;
    frame[12] = 1;
    frame[38] = 20;
    frame.push(0);
    for i in 0..20u8 {
        if i == 0 { frame.extend_from_slice(&[2, 0]); } else { frame.push(6); }
        frame.extend_from_slice(&[i * 3, 0, i * 3 + 1, 0, i + 1, 99 - i]);
    }
    let wire = |data: &Vec<u8>, version| {
        encode_with_packing(&mut vec![data.clone()], &mut vec![], 0, 0, version).unwrap()
    };
    assert_eq!(wire(&frame, V2), wire(&frame, V1));
    assert!(wire(&frame, V1).len() < wire(&frame, Off).len());
    // A control event uses a different field layout. Fall back for the
    // complete subframe even after other records have been encoded.
    let last = frame.len() - 7;
    frame[last] = 64;
    assert_eq!(wire(&frame, V2), wire(&frame, V1));
    for (layout, data) in [combat(), components()] {
        frame.truncate(40);
        let (a, b) = match layout {
            Layout::Components(n) => { frame[..3].copy_from_slice(b"IP\x02"); (n, 0) }
            Layout::Combat(n, m) => (n, m),
        };
        frame[36..38].copy_from_slice(&(a as u16).to_le_bytes());
        frame[38..40].copy_from_slice(&(b as u16).to_le_bytes());
        frame.extend_from_slice(&data);
        let packet = wire(&frame, V2);
        assert!(packet.len() <= wire(&frame, V1).len());
        let mut seen = 0;
        visit_coalesced_subframes::<BundleError, _>(&packet, |bytes| {
            assert_eq!(bytes, frame);
            seen += 1;
            Ok(())
        }).unwrap();
        assert_eq!(seen, 1);
    }
}
