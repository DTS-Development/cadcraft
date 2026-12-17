//! The zero vertex widths and bulges in the DXF a DWG is read through.
//!
//! The DWG decoder writes groups 40, 41 and 42 (start width, end width, bulge) after every
//! LWPOLYLINE vertex, `0.0` when the vertex has none. That is three of the five group pairs of a
//! vertex, and every group becomes a tag of the whole-file tag list the DXF reader parses, so a
//! drawing of many polylines held more than twice the tags it needs. [`crate::dxf_read`] reads a
//! missing 40, 41 or 42 as 0.0, so these pairs are dropped before it parses: the drawing read is
//! the same. Only the DWG path needs this; a DXF file is read as written.

/// `dxf` without the groups 40, 41 and 42 of LWPOLYLINEs whose value is written `0.0`. The text
/// is handled as bytes, compacted in place: a drawing from before 2007 is written in its code
/// page, which is not UTF-8, and every other byte is kept as it was. Binary DXF comes back as it
/// was, and so does an unpaired last line.
pub(crate) fn drop_zero_vertex_widths(mut dxf: Vec<u8>) -> Vec<u8> {
    if dxf.starts_with(b"AutoCAD Binary DXF") {
        return dxf;
    }
    // The end of the line starting at `from` (past its `\n`), or the end of the text.
    let line_end = |buf: &[u8], from: usize| buf.get(from..).and_then(|b| b.iter().position(|c| *c == b'\n')).map_or(buf.len(), |i| from + i + 1);
    // `read` walks the text pair by pair; `write` is where the kept pairs go.
    let (mut read, mut write) = (0, 0);
    let mut in_lwpolyline = false;
    while read < dxf.len() {
        let code_end = line_end(&dxf, read);
        if code_end >= dxf.len() {
            break;
        }
        let value_end = line_end(&dxf, code_end);
        let code = dxf.get(read..code_end).unwrap_or_default().trim_ascii();
        let value = dxf.get(code_end..value_end).unwrap_or_default().trim_ascii();
        let drop = match code {
            b"0" => {
                in_lwpolyline = value == b"LWPOLYLINE";
                false
            }
            b"40" | b"41" | b"42" => in_lwpolyline && value == b"0.0",
            _ => false,
        };
        if !drop {
            if write != read {
                dxf.copy_within(read..value_end, write);
            }
            write += value_end - read;
        }
        read = value_end;
    }
    // An unpaired last line is kept as it is.
    let rest = dxf.len() - read;
    if write != read {
        dxf.copy_within(read.., write);
    }
    dxf.truncate(write + rest);
    dxf
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As the DWG decoder writes it: right-aligned codes, CRLF, 40/41/42 after every vertex.
    fn lwpolyline(extrusion_z: &str, vertices: &[(&str, &str, &str)]) -> String {
        let mut s = String::from("  0\r\nLWPOLYLINE\r\n  5\r\n2A\r\n100\r\nAcDbEntity\r\n  8\r\n0\r\n100\r\nAcDbPolyline\r\n 90\r\n");
        s.push_str(&format!("{}\r\n 70\r\n1\r\n 43\r\n0.0\r\n", vertices.len()));
        for (i, (sw, ew, bulge)) in vertices.iter().enumerate() {
            s.push_str(&format!(" 10\r\n{}.5\r\n 20\r\n-{}.25\r\n 40\r\n{sw}\r\n 41\r\n{ew}\r\n 42\r\n{bulge}\r\n", i * 3, i + 1));
        }
        s.push_str(&format!("210\r\n0.0\r\n220\r\n0.0\r\n230\r\n{extrusion_z}\r\n"));
        s
    }

    fn dxf(entities: &str) -> Vec<u8> {
        format!("  0\r\nSECTION\r\n  2\r\nENTITIES\r\n{entities}  0\r\nENDSEC\r\n  0\r\nEOF\r\n").into_bytes()
    }

    fn zeros(n: usize) -> Vec<(&'static str, &'static str, &'static str)> {
        vec![("0.0", "0.0", "0.0"); n]
    }

    /// Read before and after, and written back: the same drawing and the same bytes (a bulge of
    /// 0.0 and -0.0 are equal as numbers, so the written text is compared too).
    fn same_drawing(before: &[u8], after: &[u8]) {
        let (a, b) = (crate::dxf_read::read(before).unwrap(), crate::dxf_read::read(after).unwrap());
        assert_eq!(a, b);
        assert_eq!(crate::write(&a, "a.dxf").unwrap(), crate::write(&b, "b.dxf").unwrap());
        let bulges = |d: &cadcraft_doc::Drawing| {
            d.model
                .iter()
                .filter_map(|e| match &e.kind {
                    cadcraft_doc::EntityKind::LwPolyline(p) => Some(p.vertices.iter().map(|v| v.bulge.to_bits()).collect::<Vec<_>>()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(bulges(&a), bulges(&b));
    }

    #[test]
    fn zero_widths_and_bulges_are_dropped_and_the_drawing_read_is_the_same() {
        let before = dxf(&lwpolyline("1.0", &zeros(4)));
        let after = drop_zero_vertex_widths(before.clone());
        let text = String::from_utf8(after.clone()).unwrap();
        assert!(!text.contains(" 40\r\n") && !text.contains(" 41\r\n") && !text.contains(" 42\r\n"), "{text}");
        // The constant width (43) and every other group stay, in order and with their line ends.
        let kept =
            String::from_utf8(before.clone()).unwrap().replace(" 40\r\n0.0\r\n", "").replace(" 41\r\n0.0\r\n", "").replace(" 42\r\n0.0\r\n", "");
        assert_eq!(text, kept);
        same_drawing(&before, &after);
    }

    /// Mirrored (extrusion z < 0), the reader negates every bulge, the missing ones too.
    #[test]
    fn a_mirrored_polyline_reads_the_same() {
        let before = dxf(&lwpolyline("-1.0", &zeros(3)));
        same_drawing(&before, &drop_zero_vertex_widths(before.clone()));
    }

    #[test]
    fn non_zero_values_negative_zero_and_other_entities_are_kept() {
        let poly = lwpolyline("1.0", &[("0.5", "0.0", "0.0"), ("0.0", "1.25", "-0.0"), ("0.0", "0.0", "0.414")]);
        let circle = "  0\r\nCIRCLE\r\n  5\r\n2B\r\n100\r\nAcDbEntity\r\n  8\r\n0\r\n100\r\nAcDbCircle\r\n 10\r\n1.0\r\n 20\r\n2.0\r\n 30\r\n0.0\r\n 40\r\n0.0\r\n";
        let text = "  0\r\nTEXT\r\n  5\r\n2C\r\n100\r\nAcDbEntity\r\n  8\r\n0\r\n100\r\nAcDbText\r\n 10\r\n0.0\r\n 20\r\n0.0\r\n 30\r\n0.0\r\n 40\r\n0.0\r\n  1\r\nx\r\n 41\r\n0.0\r\n";
        let before = dxf(&format!("{poly}{circle}{text}"));
        let after = String::from_utf8(drop_zero_vertex_widths(before.clone())).unwrap();
        assert!(after.contains(" 40\r\n0.5\r\n") && after.contains(" 41\r\n1.25\r\n"));
        assert!(after.contains(" 42\r\n-0.0\r\n") && after.contains(" 42\r\n0.414\r\n"));
        assert!(after.ends_with(&format!("{circle}{text}  0\r\nENDSEC\r\n  0\r\nEOF\r\n")), "{after}");
        assert_eq!(after.matches(" 40\r\n").count(), 3);
        same_drawing(&before, after.as_bytes());
    }

    /// A drawing from before 2007 is in its code page: a byte that is not UTF-8 stays as it is.
    #[test]
    fn code_page_bytes_lf_endings_and_an_unpaired_tail_are_kept() {
        let mut before = b"0\nTEXT\n1\ncaf".to_vec();
        before.push(0xE9);
        before.extend_from_slice(b"\n0\nLWPOLYLINE\n10\n1.0\n20\n2.0\n40\n0.0\n42\n0.0\n0\nEOF\n999");
        let mut expected = b"0\nTEXT\n1\ncaf".to_vec();
        expected.push(0xE9);
        expected.extend_from_slice(b"\n0\nLWPOLYLINE\n10\n1.0\n20\n2.0\n0\nEOF\n999");
        assert_eq!(drop_zero_vertex_widths(before), expected);
    }

    #[test]
    fn binary_dxf_and_text_without_polylines_come_back_as_they_were() {
        let binary = b"AutoCAD Binary DXF\r\n\x1a\x00\x00\x00LWPOLYLINE\x00\x28\x00".to_vec();
        assert_eq!(drop_zero_vertex_widths(binary.clone()), binary);
        let plain = dxf("  0\r\nCIRCLE\r\n 40\r\n0.0\r\n");
        assert_eq!(drop_zero_vertex_widths(plain.clone()), plain);
        assert_eq!(drop_zero_vertex_widths(Vec::new()), Vec::<u8>::new());
    }
}
