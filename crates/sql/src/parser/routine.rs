use super::*;

impl Parser<'_> {
    pub(super) fn sequence(&mut self, mode: Option<CreateMode>) -> Result<Command> {
        let if_exists = mode.is_none() && self.eat_words(&["IF", "EXISTS"]);
        let name = self.name()?;
        if mode.is_none() {
            if self.eat_words(&["RENAME", "TO"]) {
                return Ok(Command::Rename {
                    object_type: ObjectType::Sequence,
                    if_exists,
                    new_name: qualify_like(self.name()?, &name),
                    name,
                });
            }
            self.expect_word("SET")?;
        }
        let start = if mode.is_some() && self.eat_word("START") {
            self.eat_word("WITH");
            self.equals();
            Some(self.signed_integer()?)
        } else {
            None
        };
        let increment = if self.eat_word("INCREMENT") {
            self.eat_word("BY");
            self.equals();
            let n = self.signed_integer()?;
            if n <= 0 {
                return Err(syntax("Sequence increment must be positive"));
            }
            Some(n)
        } else {
            None
        };
        let comment = self.comment_clause()?;
        if mode.is_none() && increment.is_none() == comment.is_none() {
            return Err(syntax("Expected INCREMENT or COMMENT"));
        }
        Ok(Command::Sequence {
            mode,
            if_exists,
            name,
            start,
            increment,
            comment,
        })
    }

    pub(super) fn function_types(&mut self, kind: ObjectType) -> Result<Option<Vec<String>>> {
        if kind != ObjectType::Function {
            return Ok(None);
        }
        self.expect_symbol("(")?;
        let mut types = Vec::new();
        if !self.eat_symbol(")") {
            loop {
                types.push(self.data_type()?);
                if self.eat_symbol(")") {
                    break;
                }
                self.expect_symbol(",")?;
            }
        }
        Ok(Some(types))
    }

    pub(super) fn function(&mut self, replace: bool, secure: bool) -> Result<Command> {
        let mode = self.create_mode(replace)?;
        let name = self.name()?;
        self.expect_symbol("(")?;
        let mut args = Vec::new();
        if !self.eat_symbol(")") {
            loop {
                let key = self.ident()?;
                if args.iter().any(|(k, _)| k == &key) {
                    return Err(syntax("Duplicate SQL function argument"));
                }
                args.push((key, self.data_type()?));
                if self.eat_symbol(")") {
                    break;
                }
                self.expect_symbol(",")?;
            }
        }
        self.expect_word("RETURNS")?;
        let return_type = self.data_type()?;
        if self.eat_word("LANGUAGE") {
            self.expect_word("SQL")?
        }
        let comment = self.comment_clause()?;
        self.expect_word("AS")?;
        let mut body = self.string()?;
        if tokenize(&body)?
            .first()
            .is_some_and(|t| t.is_word("SELECT"))
        {
            body = format!("({body})");
        }
        query::parse_expr(&body)?;
        Ok(Command::CreateFunction {
            mode,
            name,
            args,
            return_type,
            body,
            secure,
            comment,
        })
    }
}
