//! Names of authors and narrators, as they are found in tags and folders.

const SUFFIXES: &[&str] = &["esq", "esquire", "jr", "jnr", "sr", "snr", "2", "ii", "iii", "iv", "md", "phd", "j.d.", "ll.m.", "m.d.", "d.o.", "d.c.", "p.c.", "ph.d."];
const PREFIXES: &[&str] = &["ab", "bar", "bin", "da", "dal", "de", "de la", "del", "della", "der", "di", "du", "ibn", "l'", "la", "le", "san", "st", "st.", "ste", "ter", "van", "van de", "van der", "van den", "vel", "ver", "vere", "von"];
const TITLES: &[&str] = &["dr", "miss", "mr", "mrs", "ms", "prof", "sir", "frau", "herr", "hr", "monsieur", "captain", "doctor", "judge", "officer", "professor", "ind", "misc", "mx"];
const AND: &[&str] = &["&", "and", "et", "e", "of", "the", "und", "y"];
const KEEP_CASE: &[&str] = &["e", "y", "av", "af", "da", "dal", "de", "del", "der", "di", "la", "le", "van", "der", "den", "vel", "von", "II", "III", "IV", "J.D.", "LL.M.", "M.D.", "D.O.", "D.C.", "Ph.D."];

#[derive(Default, Debug, PartialEq)]
struct Name {
    first: String,
    middle: String,
    last: String,
}

fn capital(word: &str) -> String {
    let mut letters = word.chars();
    letters.next().map(|c| c.to_uppercase().collect::<String>() + &letters.as_str().to_lowercase()).unwrap_or_default()
}

/// "JOHN SMITH" => "John Smith". Only for names that are all upper or all lower case.
fn fix_case(text: &str) -> String {
    let one = |word: &str| {
        if let Some(known) = KEEP_CASE.iter().find(|k| k.to_lowercase() == word.to_lowercase()) {
            return known.to_string();
        }
        if word.chars().count() == 1 {
            return word.to_uppercase();
        }
        let letters: Vec<char> = word.chars().collect();
        let is_mc = letters.len() > 2 && !letters[0].is_lowercase() && !letters[1].is_uppercase() && letters[2..].iter().all(|c| !c.is_lowercase());
        if is_mc {
            return letters[..3].iter().collect::<String>() + &letters[3..].iter().collect::<String>().to_lowercase();
        }
        capital(word)
    };
    text.split(' ').map(one).collect::<Vec<_>>().join(" ")
}

/// Words in quotes or brackets in the middle of a name are a nickname
fn without_nicknames(name: &str) -> String {
    static NICK: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"\s(?:[‘’']([^‘’']+)[‘’']|[“”"]([^“”"]+)[“”"]|\[([^\]]+)\]|\(([^\)]+)\)),?\s"#).expect("fixed pattern"));
    let padded = format!(" {name} ");
    NICK.replace_all(&padded, " ").trim().to_string()
}

fn take_listed(parts: &mut Vec<String>, commas: &mut Vec<bool>, list: &[&str], from: usize) {
    for i in (from..parts.len()).rev() {
        let word = parts[i].strip_suffix('.').unwrap_or(&parts[i]).to_lowercase();
        if list.contains(&word.as_str()) || list.contains(&format!("{word}.").as_str()) {
            parts.remove(i);
            // The comma stays, either before or after
            if commas[i] {
                commas.remove(i + 1);
            } else {
                commas.remove(i);
            }
        }
    }
}

fn parse_full(input: &str) -> Name {
    let input = input.trim();
    let single_case = !input.is_empty() && (input == input.to_uppercase() || input == input.to_lowercase());
    let mut name = split_full(&without_nicknames(input));
    if single_case {
        name = Name { first: fix_case(&name.first), middle: fix_case(&name.middle), last: fix_case(&name.last) };
    }
    name
}

fn split_full(input: &str) -> Name {
    let mut name = Name::default();
    if input.trim().is_empty() {
        return name;
    }
    let mut parts = Vec::new();
    // commas[i]: there is a comma before part i
    let mut commas = vec![false];
    for part in input.split(' ') {
        parts.push(part.strip_suffix(',').unwrap_or(part).to_string());
        commas.push(part.ends_with(','));
    }
    take_listed(&mut parts, &mut commas, SUFFIXES, 1);
    if parts.is_empty() {
        return name;
    }
    take_listed(&mut parts, &mut commas, TITLES, 0);
    if parts.is_empty() {
        return name;
    }
    // "van" belongs to the word after it
    for i in (0..parts.len().saturating_sub(1)).rev() {
        if PREFIXES.contains(&parts[i].to_lowercase().as_str()) {
            let next = parts.remove(i + 1);
            parts[i] = format!("{} {next}", parts[i]);
            commas.remove(i + 1);
        }
    }
    // "Jane and Joe Doe"
    if parts.len() > 2 {
        let mut i = parts.len() as i64 - 3;
        while i >= 0 {
            let at = i as usize;
            if at + 2 < parts.len() && AND.contains(&parts[at + 1].to_lowercase().as_str()) {
                parts[at] = format!("{} {} {}", parts[at], parts[at + 1], parts[at + 2]);
                parts.drain(at + 1..at + 3);
                commas.drain(at + 1..at + 3);
                i -= 1;
            }
            i -= 1;
        }
    }
    commas.pop();
    let first_comma = commas.iter().position(|c| *c);
    let mut count = commas.iter().filter(|c| **c).count();
    // Everything after a second comma is a suffix
    if first_comma.is_some_and(|i| i > 1) || count > 1 {
        for i in (2..parts.len()).rev() {
            if !commas[i] {
                break;
            }
            parts.remove(i);
            commas.remove(i);
            count -= 1;
        }
    }
    if count > 0 {
        if let Some(at) = commas.iter().position(|c| *c).filter(|at| *at > 0) {
            name.last = parts.drain(..at).collect::<Vec<_>>().join(" ");
        }
    } else {
        name.last = parts.pop().unwrap_or_default();
    }
    if !parts.is_empty() {
        name.first = parts.remove(0);
        name.middle = parts.join(" ");
    }
    name
}

/// First and last name. The middle name belongs to the first one.
fn first_last(text: &str) -> (String, String) {
    let name = parse_full(text);
    let first = if !name.first.is_empty() && !name.middle.is_empty() { format!("{} {}", name.first, name.middle) } else { name.first };
    (first, name.last)
}

/// "Brandon Sanderson" => "Sanderson, Brandon"
pub fn last_first(name: &str) -> String {
    match first_last(name) {
        (first, last) if last.is_empty() => first,
        (first, last) if first.is_empty() => last,
        (first, last) => format!("{last}, {first}"),
    }
}

pub fn dedupe<S: AsRef<str>>(names: &[S]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let name = name.as_ref().trim();
        if !name.is_empty() && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// "Sanderson, Brandon & Jordan, Robert", "Terry Goodkind, Ryan Buell" and so on
pub fn parse(text: &str) -> Vec<String> {
    if text.is_empty() {
        return vec![];
    }
    let separator = if text.contains('&') {
        "&"
    } else if text.contains(" and ") {
        " and "
    } else if text.contains(';') {
        ";"
    } else {
        ","
    };
    let mut parts: Vec<&str> = text.split(separator).flat_map(|p| p.split(',')).map(str::trim).collect();
    let is_cjk = |c: char| matches!(c, '\u{4e00}'..='\u{9fff}' | '\u{3040}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}');
    if parts[0].contains(is_cjk) {
        return dedupe(&parts);
    }
    let mut names = Vec::new();
    if parts.len() == 1 {
        names.push(first_last(text));
    } else {
        // "Sanderson, Brandon": the first part is a last name alone
        let starts_with_last = text.contains(',') && (!parts[0].contains(' ') || parse_full(parts[0]).first.is_empty());
        if starts_with_last {
            if !parts.len().is_multiple_of(2) {
                parts.pop();
            }
            names.extend(parts.chunks(2).map(|c| (c[1].to_string(), c[0].to_string())));
        } else {
            names.extend(parts.iter().map(|p| first_last(p)));
        }
    }
    let joined: Vec<String> = names.into_iter().filter(|(f, l)| !f.is_empty() || !l.is_empty()).map(|(first, last)| if first.is_empty() { last } else { format!("{first} {last}") }).collect();
    dedupe(&joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The cases of the original tests
    #[test]
    fn name_lists() {
        let cases: &[(&str, &[&str])] = &[
            ("John Smith", &["John Smith"]),
            ("John Smith, Jane Doe", &["John Smith", "Jane Doe"]),
            ("Smith, John", &["John Smith"]),
            ("Smith, John, Doe, Jane", &["John Smith", "Jane Doe"]),
            ("John Smith & Jane Doe", &["John Smith", "Jane Doe"]),
            ("John Smith and Jane Doe", &["John Smith", "Jane Doe"]),
            ("John Smith; Jane Doe", &["John Smith", "Jane Doe"]),
            ("Smith, John & Doe, Jane", &["John Smith", "Jane Doe"]),
            ("Ludwig von Mises", &["Ludwig von Mises"]),
            ("von Mises, Ludwig", &["Ludwig von Mises"]),
            ("John Smith, John Smith", &["John Smith"]),
            ("東野 圭吾, 村上 春樹", &["東野 圭吾", "村上 春樹"]),
            ("J.R.R. Tolkien", &["J.R.R. Tolkien"]),
            ("Plato", &["Plato"]),
            ("john smith", &["John Smith"]),
        ];
        for (text, names) in cases {
            assert_eq!(parse(text), *names, "{text}");
        }
    }

    #[test]
    fn last_name_first() {
        assert_eq!(last_first("Brandon Sanderson"), "Sanderson, Brandon");
        assert_eq!(last_first("Ursula K. Le Guin"), "Le Guin, Ursula K.");
        assert_eq!(last_first("Plato"), "Plato");
    }
}
