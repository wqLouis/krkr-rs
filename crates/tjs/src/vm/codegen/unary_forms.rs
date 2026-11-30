//! The unary operator family, from the token to the answer.

#[cfg(test)]
mod tests {
    //! The checks below drive the front end and the Rust executor over the forms
    //! the grammar gives the dollar, the invalidate and the three cast operators.
    //! Each assertion cites the line that makes it the reference's behaviour.

    use std::rc::Rc;

    use crate::Tjs2Engine;
    use crate::vm::codegen::opcode::vm;
    use crate::vm::compile;
    use crate::vm::lexer::{Lexer, TokenKind};
    use crate::vm::runtime::bridge::{SharedGlobals, global_members};
    use crate::vm::runtime::engine::{eval_with_members, run_with_members};
    use crate::vm::runtime::variant::Variant;

    /// The kinds of the tokens the analyser produces for a piece of script.
    fn kinds(text: &str) -> Vec<TokenKind> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut lexer = Lexer::new(&units);
        let mut kinds = Vec::new();
        while let Some(token) = lexer.next_token().expect("the text scans") {
            kinds.push(token.kind);
        }
        kinds
    }

    /// The instructions the front end emits for a script with one unary form.
    fn instructions(script: &str) -> Vec<i32> {
        let image = compile(script, "unary_forms").expect("the script compiles");
        image.generator.contexts()[0].code().to_vec()
    }

    /// An engine with the operand wrapper one session's expressions use.
    struct Session {
        /// The engine that runs the expressions.
        engine: Rc<Tjs2Engine>,
        /// The globals that hold the wrapper across expressions.
        globals: SharedGlobals,
    }

    impl Session {
        /// Starts an engine and declares the wrapper.
        fn new() -> Self {
            let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
            let globals = global_members();
            if let Err(error) = run_with_members(
                engine.clone(),
                "function w(x) { return x; }",
                "unary_setup",
                globals.clone(),
            ) {
                panic!("the wrapper does not run: {error:?}");
            }
            Self { engine, globals }
        }

        /// Runs one expression in the Rust executor.
        fn answer(&self, expression: &str) -> Result<Variant, String> {
            eval_with_members(
                self.engine.clone(),
                expression,
                "unary_forms",
                self.globals.clone(),
            )
            .map_err(|failure| failure.error.to_string())
        }
    }

    /// The text an answer holds.
    fn text(answer: &Variant) -> String {
        match answer {
            Variant::String(text) => text.to_string(),
            other => panic!("the answer is not text: {}", other.type_name()),
        }
    }

    /// `dollar` is the operator token in both positions, and is not a name unit.
    ///
    /// The analyser returns `T_DOLLAR` for the character wherever it appears, and
    /// a name is built from letters, digits and the underscore only
    /// (reference/krkr2/cpp/core/tjs2/tjsLex.cpp:1426,
    /// reference/krkr2/cpp/core/tjs2/tjsLex.cpp:1505).
    #[test]
    fn dollar_is_an_operator_token_and_not_a_name_unit() {
        assert_eq!(kinds("$65"), vec![TokenKind::Dollar, TokenKind::ConstVal]);
        assert_eq!(
            kinds("a$b"),
            vec![TokenKind::Symbol, TokenKind::Dollar, TokenKind::Symbol]
        );
    }

    /// The two unary operators emit the instructions the generator names.
    ///
    /// The grammar makes `MakeNP1` nodes for the two forms, and the generator
    /// lowers them to the character and invalidate instructions
    /// (reference/krkr2/cpp/core/tjs2/bison/tjs.y:648,
    /// reference/krkr2/cpp/core/tjs2/bison/tjs.y:655,
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:1752,
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:1761).
    #[test]
    fn dollar_and_invalidate_emit_chr_and_inv() {
        for (script, opcode) in [
            ("function w(x) { return x; } out = $w(65);", vm::CHR),
            ("var x = 3; out = invalidate x;", vm::INV),
        ] {
            let code = instructions(script);
            assert!(
                code.contains(&opcode),
                "{script} did not emit {opcode}: {code:?}"
            );
        }
    }

    /// Each of the six cast forms emits its conversion instruction.
    ///
    /// The grammar gives the keyword and the parenthesised keyword the same node,
    /// and the generator lowers the three tokens to the same three instructions
    /// (reference/krkr2/cpp/core/tjs2/bison/tjs.y:658-663,
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:1780-1787).
    #[test]
    fn the_six_cast_forms_emit_int_real_and_str() {
        let prefix = "function w(x) { return x; } ";
        for (form, opcode) in [
            ("out = int w(3.9);", vm::INT),
            ("out = (int)w(3.9);", vm::INT),
            ("out = real w(3);", vm::REAL),
            ("out = (real)w(3);", vm::REAL),
            ("out = string w(3);", vm::STR),
            ("out = (string)w(3);", vm::STR),
        ] {
            let script = format!("{prefix}{form}");
            let code = instructions(&script);
            assert!(
                code.contains(&opcode),
                "{script} did not emit {opcode}: {code:?}"
            );
        }
    }

    /// The dollar answers the one-unit text of the operand's integer code.
    ///
    /// `CharacterCodeFrom` stores the integer in a code unit and ends the text at
    /// the first zero unit; a real truncates, a numeric text reads as a number and
    /// an empty value reads as zero. An object has no integer conversion
    /// (reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1055,
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2676,
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.h:862).
    #[test]
    fn dollar_answers_the_character_of_its_code() {
        let session = Session::new();
        for (expression, expected) in [
            ("$w(65)", "A"),
            ("$w(65.9)", "A"),
            ("$w(\"65\")", "A"),
            ("$w(0)", ""),
            ("$w(65536)", ""),
            ("$w(void)", ""),
        ] {
            let answer = session.answer(expression).expect("the expression runs");
            assert_eq!(text(&answer), expected, "{expression}");
        }
        assert!(
            session.answer("$w(%[])").is_err(),
            "an object has no integer code"
        );
    }

    /// The cast forms answer the variant's own conversions.
    ///
    /// `ToInteger`, `ToReal` and `ToString` convert an empty value to zero, zero
    /// and the empty text, truncate a real for the integer and render an integer
    /// for the text (reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1094-1106,
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:405,
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:460,
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:468).
    #[test]
    fn the_cast_forms_answer_the_conversions() {
        let session = Session::new();
        for expression in ["int w(3.9)", "(int)w(3.9)"] {
            let answer = session.answer(expression).expect("the expression runs");
            assert!(
                matches!(&answer, Variant::Integer(3)),
                "{expression}: {}",
                answer.type_name()
            );
        }
        for expression in ["real w(3)", "(real)w(3)"] {
            let answer = session.answer(expression).expect("the expression runs");
            assert!(
                matches!(&answer, Variant::Real(value) if *value == 3.0),
                "{expression}: {}",
                answer.type_name()
            );
        }
        for expression in ["string w(3)", "(string)w(3)"] {
            let answer = session.answer(expression).expect("the expression runs");
            assert_eq!(text(&answer), "3", "{expression}");
        }
    }

    /// The text a real conversion renders is the variant's own rendering.
    ///
    /// The string conversion of a real goes through the engine's real-to-text
    /// rule (reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:423).
    #[test]
    fn a_string_cast_renders_a_real() {
        let session = Session::new();
        let answer = session
            .answer("(string)w(3.5)")
            .expect("the expression runs");
        assert_eq!(text(&answer), "3.5");
    }
}
