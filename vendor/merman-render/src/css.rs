// stencil patch: adapt merman-render's CSS tokenization and rule-list helpers
// onto stencil-css + stencil-color instead of cssparser.

use std::fmt;

pub(crate) use stencil_css::{
    BasicParseError, CowStr as CowRcStr, Delimiter, Parser, ParserState, SourceLocation,
    SourcePosition, SyntaxError as ParseError, Token, parse_important, serialize_identifier,
    serialize_name,
};

pub(crate) trait ToCss {
    fn to_css_string(&self) -> String;
}

impl ToCss for Token<'_> {
    fn to_css_string(&self) -> String {
        Token::to_css_string(self)
    }
}

pub(crate) struct CssStringWriter<'a, W: fmt::Write + ?Sized> {
    inner: &'a mut W,
}

impl<'a, W: fmt::Write + ?Sized> CssStringWriter<'a, W> {
    pub(crate) fn new(inner: &'a mut W) -> Self {
        Self { inner }
    }
}

impl<W: fmt::Write + ?Sized> fmt::Write for CssStringWriter<'_, W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        stencil_css::serialize_string_contents(s, &mut self.inner)
    }
}

pub(crate) mod color {
    pub(crate) fn parse_named_color(name: &str) -> Result<(u8, u8, u8), ()> {
        stencil_color::css::named(name)
            .map(|rgb| (rgb.r(), rgb.g(), rgb.b()))
            .ok_or(())
    }

    pub(crate) fn parse_hash_color(bytes: &[u8]) -> Result<(u8, u8, u8, u8), ()> {
        let hex = std::str::from_utf8(bytes).map_err(|_| ())?;
        if hex.starts_with('#') {
            return Err(());
        }
        stencil_color::Rgba8::parse_hex(hex)
            .map(|c| {
                let [r, g, b, a] = c.0;
                (r, g, b, a)
            })
            .ok_or(())
    }
}

pub(crate) trait AtRuleParser<'i> {
    type Prelude;
    type AtRule;
    type Error;

    fn parse_prelude(
        &mut self,
        _name: CowRcStr<'i>,
        _input: &mut Parser<'i>,
    ) -> Result<Self::Prelude, ParseError<Self::Error>> {
        Err(BasicParseError::AtRuleInvalid.into())
    }

    fn rule_without_block(
        &mut self,
        _prelude: Self::Prelude,
        _start: &ParserState,
    ) -> Result<Self::AtRule, ()> {
        Err(())
    }

    fn parse_block(
        &mut self,
        _prelude: Self::Prelude,
        _start: &ParserState,
        _input: &mut Parser<'i>,
    ) -> Result<Self::AtRule, ParseError<Self::Error>> {
        Err(BasicParseError::AtRuleBodyInvalid.into())
    }
}

pub(crate) trait QualifiedRuleParser<'i> {
    type Prelude;
    type QualifiedRule;
    type Error;

    fn parse_prelude(
        &mut self,
        _input: &mut Parser<'i>,
    ) -> Result<Self::Prelude, ParseError<Self::Error>> {
        Err(BasicParseError::QualifiedRuleInvalid.into())
    }

    fn parse_block(
        &mut self,
        _prelude: Self::Prelude,
        _start: &ParserState,
        _input: &mut Parser<'i>,
    ) -> Result<Self::QualifiedRule, ParseError<Self::Error>> {
        Err(BasicParseError::QualifiedRuleInvalid.into())
    }
}

pub(crate) struct StyleSheetParser<'i, 'a, P> {
    input: &'a mut Parser<'i>,
    parser: &'a mut P,
}

impl<'i, 'a, P> StyleSheetParser<'i, 'a, P> {
    pub(crate) fn new(input: &'a mut Parser<'i>, parser: &'a mut P) -> Self {
        Self { input, parser }
    }
}

impl<'i, P, R, E> Iterator for StyleSheetParser<'i, '_, P>
where
    P: QualifiedRuleParser<'i, QualifiedRule = R, Error = E>
        + AtRuleParser<'i, AtRule = R, Error = E>,
{
    type Item = Result<R, (ParseError<E>, &'i str, SourceLocation)>;

    fn next(&mut self) -> Option<Self::Item> {
        let start = loop {
            self.input.skip_whitespace();
            let state = self.input.state();
            match self.input.next() {
                Ok(Token::CDO | Token::CDC) => continue,
                Ok(_) => {
                    self.input.reset(&state);
                    break state;
                }
                Err(_) => return None,
            }
        };
        let start_pos = start.position();
        let start_loc = self.input.current_source_location();
        let res = match self.input.next().cloned() {
            Ok(Token::AtKeyword(name)) => {
                let prelude = self.input.parse_until_before(
                    Delimiter::CURLY_BRACKET_BLOCK | Delimiter::SEMICOLON,
                    |sub| AtRuleParser::parse_prelude(self.parser, name, sub),
                );
                match self.input.next() {
                    Ok(Token::CurlyBracketBlock) => match prelude {
                        Ok(prelude) => self.input.parse_nested_block(|sub| {
                            AtRuleParser::parse_block(self.parser, prelude, &start, sub)
                        }),
                        Err(err) => {
                            let _ = self.input.parse_nested_block(|_| Ok::<(), ParseError<()>>(()));
                            Err(err)
                        }
                    },
                    Ok(Token::Semicolon) | Err(_) => match prelude {
                        Ok(prelude) => AtRuleParser::rule_without_block(self.parser, prelude, &start)
                            .map_err(|()| BasicParseError::AtRuleInvalid.into()),
                        Err(err) => Err(err),
                    },
                    Ok(_) => Err(BasicParseError::AtRuleInvalid.into()),
                }
            }
            Ok(_) => {
                self.input.reset(&start);
                let prelude = self
                    .input
                    .parse_until_before(Delimiter::CURLY_BRACKET_BLOCK, |sub| {
                        QualifiedRuleParser::parse_prelude(self.parser, sub)
                    });
                match self.input.next() {
                    Ok(Token::CurlyBracketBlock) => match prelude {
                        Ok(prelude) => self.input.parse_nested_block(|sub| {
                            QualifiedRuleParser::parse_block(self.parser, prelude, &start, sub)
                        }),
                        Err(err) => {
                            let _ = self.input.parse_nested_block(|_| Ok::<(), ParseError<()>>(()));
                            Err(err)
                        }
                    },
                    _ => match prelude {
                        Ok(_) => Err(BasicParseError::EndOfInput.into()),
                        Err(err) => Err(err),
                    },
                }
            }
            Err(_) => return None,
        };
        Some(res.map_err(|err| (err, self.input.slice_from(start_pos), start_loc)))
    }
}
