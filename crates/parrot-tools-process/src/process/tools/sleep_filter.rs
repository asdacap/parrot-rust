use std::io;

pub(super) fn filter_leading_sleep(command: &str) -> io::Result<Option<String>> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .map_err(io::Error::other)?;
    let tree = parser
        .parse(command, None)
        .ok_or_else(|| io::Error::other("Bash parsing did not complete"))?;
    let root = tree.root_node();
    if root.has_error() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot filter leading sleep from invalid Bash syntax",
        ));
    }
    let mut node = root;
    loop {
        let next = match node.kind() {
            "program" | "list" | "pipeline" => node.named_child(0),
            "redirected_statement" => node.child_by_field_name("body"),
            "command" => break,
            _ => return Ok(None),
        };
        let Some(next) = next else {
            return Ok(None);
        };
        node = next;
    }
    let Some(name) = node.child_by_field_name("name") else {
        return Ok(None);
    };
    if name.start_byte() != node.start_byte() || &command[name.byte_range()] != "sleep" {
        return Ok(None);
    }
    let mut filtered = command.to_owned();
    // Unlike `:`, an ordinary builtin does not exit POSIX Bash on redirect errors.
    filtered.replace_range(name.byte_range(), "true");
    Ok(Some(filtered))
}
