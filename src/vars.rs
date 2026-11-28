#[derive(Debug, PartialEq)]
pub struct UnsetVar(pub String);

/// Expands `$NAME` and `${NAME}` from `var`. A lone `$` is kept as is.
pub fn expand(value: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<String, UnsetVar> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, tail) = match after.strip_prefix('{') {
            Some(braced) => match braced.find('}') {
                Some(end) => (&braced[..end], &braced[end + 1..]),
                None => ("", after),
            },
            None => {
                let end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                (&after[..end], &after[end..])
            }
        };
        if name.is_empty() {
            out.push('$');
            rest = after;
            continue;
        }
        out.push_str(&var(name).ok_or_else(|| UnsetVar(name.to_string()))?);
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_keeps_a_lone_dollar() {
        assert_eq!(expand("cost $ 5 ${", &|_| None).unwrap(), "cost $ 5 ${");
    }
}
