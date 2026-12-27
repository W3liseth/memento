//! Valeurs échangées avec PipeWire (« SPA POD ») : une taille, un type, puis le contenu, aligné
//! sur huit octets.

const ID: u32 = 3;
const INT: u32 = 4;
const RECTANGLE: u32 = 10;
const FRACTION: u32 = 11;
const OBJECT: u32 = 15;
const CHOICE: u32 = 19;

const CHOICE_NONE: u32 = 0;
const CHOICE_RANGE: u32 = 1;
const CHOICE_ENUM: u32 = 3;
const CHOICE_FLAGS: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Value {
    Id(u32),
    Int(i32),
    Rectangle(u32, u32),
    Fraction(u32, u32),
}

impl Value {
    fn kind(self) -> u32 {
        match self {
            Self::Id(_) => ID,
            Self::Int(_) => INT,
            Self::Rectangle(..) => RECTANGLE,
            Self::Fraction(..) => FRACTION,
        }
    }

    fn bytes(self) -> Vec<u8> {
        match self {
            Self::Id(value) => value.to_ne_bytes().to_vec(),
            Self::Int(value) => value.to_ne_bytes().to_vec(),
            Self::Rectangle(a, b) | Self::Fraction(a, b) => {
                [a.to_ne_bytes(), b.to_ne_bytes()].concat()
            }
        }
    }
}

pub(super) enum Choice<'a> {
    One(Value),
    /// Préférée, puis bornes.
    Range([Value; 3]),
    /// Préférée d'abord.
    Among(&'a [Value]),
    Flags(i32),
}

fn pad(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(8), 0);
}

fn put(out: &mut Vec<u8>, numbers: &[u32]) {
    out.extend(numbers.iter().flat_map(|n| n.to_ne_bytes()));
}

/// Écrit un objet. Le tableau rendu est aligné comme PipeWire le veut.
pub(super) fn object(kind: u32, id: u32, properties: &[(u32, Choice<'_>)]) -> Vec<u64> {
    let mut body = Vec::new();
    put(&mut body, &[kind, id]);
    for (key, choice) in properties {
        put(&mut body, &[*key, 0]);
        let (way, values) = match choice {
            Choice::One(value) => {
                let bytes = value.bytes();
                put(&mut body, &[bytes.len() as u32, value.kind()]);
                body.extend(bytes);
                pad(&mut body);
                continue;
            }
            Choice::Range(values) => (CHOICE_RANGE, values.to_vec()),
            // La préférée est écrite deux fois : seule, puis dans la liste.
            Choice::Among(values) => (
                CHOICE_ENUM,
                values.first().into_iter().chain(*values).copied().collect(),
            ),
            Choice::Flags(flags) => (CHOICE_FLAGS, vec![Value::Int(*flags)]),
        };
        let Some(first) = values.first() else {
            continue;
        };
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.bytes()).collect();
        let each = first.bytes().len() as u32;
        put(&mut body, &[bytes.len() as u32 + 16, CHOICE]);
        put(&mut body, &[way, 0, each, first.kind()]);
        body.extend(bytes);
        pad(&mut body);
    }
    let mut out = Vec::new();
    put(&mut out, &[body.len() as u32, OBJECT]);
    out.extend(body);
    let (words, _) = out.as_chunks::<8>();
    words.iter().map(|word| u64::from_ne_bytes(*word)).collect()
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at + 4)?;
    Some(u32::from_ne_bytes(word.try_into().ok()?))
}

/// Valeurs retenues dans un objet complet, en-tête compris : (clé, valeur).
pub(super) fn read(pod: &[u8]) -> Vec<(u32, Value)> {
    let mut found = Vec::new();
    // En-tête, puis type et numéro de l'objet.
    let mut at = 16;
    while let (Some(key), Some(size), Some(kind)) =
        (number(pod, at), number(pod, at + 8), number(pod, at + 12))
    {
        let mut value = (at + 16, kind);
        // Une valeur arrêtée peut rester écrite comme un choix à une seule réponse.
        if kind == CHOICE && number(pod, at + 16) == Some(CHOICE_NONE) {
            value = (at + 32, number(pod, at + 28).unwrap_or(0));
        }
        let (start, kind) = value;
        let pair = || Some((number(pod, start)?, number(pod, start + 4)?));
        let read = match kind {
            ID => number(pod, start).map(Value::Id),
            INT => number(pod, start).map(|n| Value::Int(n as i32)),
            RECTANGLE => pair().map(|(a, b)| Value::Rectangle(a, b)),
            FRACTION => pair().map(|(a, b)| Value::Fraction(a, b)),
            _ => None,
        };
        found.extend(read.map(|value| (key, value)));
        at += 16 + (size as usize).next_multiple_of(8);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(words: &[u64]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_ne_bytes()).collect()
    }

    #[test]
    fn what_is_written_reads_back() {
        let size = Value::Rectangle(2560, 1440);
        let pod = object(
            0x40003,
            4,
            &[
                (1, Choice::One(Value::Id(2))),
                (0x20003, Choice::One(size)),
                (0x20004, Choice::One(Value::Fraction(60, 1))),
                (7, Choice::One(Value::Int(-3))),
            ],
        );
        let pod = bytes(&pod);
        assert_eq!(pod.len() as u32, 8 + number(&pod, 0).expect("taille"));
        assert_eq!(
            read(&pod),
            [
                (1, Value::Id(2)),
                (0x20003, size),
                (0x20004, Value::Fraction(60, 1)),
                (7, Value::Int(-3)),
            ]
        );
    }

    #[test]
    fn a_choice_starts_with_its_preferred_value() {
        let formats = [Value::Id(8), Value::Id(12)];
        let pod = bytes(&object(1, 2, &[(5, Choice::Among(&formats))]));
        // Clé, drapeaux, taille, type, sorte de choix, drapeaux, taille et type d'une valeur.
        let words: Vec<_> = (16..pod.len())
            .step_by(4)
            .map(|at| number(&pod, at))
            .collect();
        let wanted = [5, 0, 28, CHOICE, CHOICE_ENUM, 0, 4, ID, 8, 8, 12, 0];
        assert_eq!(words, wanted.map(Some));
    }

    #[test]
    fn a_truncated_value_is_ignored() {
        let pod = bytes(&object(1, 2, &[(5, Choice::One(Value::Rectangle(1, 2)))]));
        assert_eq!(read(&pod[..pod.len() - 8]), []);
        assert_eq!(read(&[]), []);
    }
}
