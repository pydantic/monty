use std::fmt::{self, Write};

use monty_types::{StringRepr, string_repr_fmt};

#[test]
fn string_repr_flushes_printable_runs_to_a_capped_writer() {
    struct CappedWriter(usize);

    impl Write for CappedWriter {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0 += 1;
            if self.0 <= 2 {
                Ok(())
            } else {
                assert!(text.starts_with('"'));
                assert!(text.len() <= 4096);
                Err(fmt::Error)
            }
        }
    }

    let input = format!("'\"{}", "x".repeat(16_384));
    let mut writer = CappedWriter(0);
    assert_eq!(string_repr_fmt(&input, &mut writer), Err(fmt::Error));
    assert_eq!(writer.0, 3);
}

#[test]
fn string_repr_chunks_preserve_utf8() {
    let input = format!("{}é\n猫", "a".repeat(4095));
    assert_eq!(StringRepr(&input).to_string(), format!("'{}é\\n猫'", "a".repeat(4095)));
}
