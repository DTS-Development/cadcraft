//! Fractional order keys for simultaneous editing: strings that sort between any two others, so
//! putting an object between two neighbours changes only that object's key. Keys are digit strings
//! (`0-9a-z`, read as a fraction 0.d1d2…) that never end in `0`; plain byte order is key order.
//!
//! A drawing grows mostly at the top (every new object is drawn last), so keys come in two forms:
//! *counted* keys, a fixed-width counter and `i` ([`initial`]), for the objects of a file in order
//! and for each object put on top ([`after`]: the next counter, so the key never grows), and keys
//! between two others ([`between`]) for the rest. Runs of counted keys are what the snapshot's
//! meta compresses ([`counter`]).

const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
const BASE: u64 = 36;
/// Digits of a counted key's counter: 36^5 (about 60 million) objects put on top in a row.
const WIDTH: usize = 5;
const COUNT_MAX: u64 = BASE * BASE * BASE * BASE * BASE;

fn val(b: u8) -> u64 {
    DIGITS.iter().position(|d| *d == b).map_or(0, |p| p as u64)
}

/// Whether `k` is a key this module could have made.
pub fn is_key(k: &str) -> bool {
    !k.is_empty() && k.len() <= 64 && k.bytes().all(|b| DIGITS.contains(&b)) && !k.ends_with('0')
}

fn counted(n: u64) -> String {
    let mut d = [b'0'; WIDTH];
    let mut n = n;
    for slot in d.iter_mut().rev() {
        *slot = DIGITS[(n % BASE) as usize];
        n /= BASE;
    }
    let mut s: String = d.iter().map(|b| *b as char).collect();
    s.push('i');
    s
}

/// The key of the `i`-th item (from 0) of a list loaded without keys: the same on every editor
/// that reads the same file.
pub fn initial(i: usize) -> String {
    counted((i as u64).saturating_add(1).min(COUNT_MAX - 1))
}

/// The counter `n` when `k` is the counted key `initial(n)`.
pub fn counter(k: &str) -> Option<u64> {
    let b = k.as_bytes();
    if b.len() != WIDTH + 1 || b[WIDTH] != b'i' || !b[..WIDTH].iter().all(|c| DIGITS.contains(c)) {
        return None;
    }
    let n = b[..WIDTH].iter().fold(0u64, |n, c| n * BASE + val(*c));
    n.checked_sub(1)
}

/// The counted key `initial(n)`.
pub fn from_counter(n: u64) -> String {
    initial(n as usize)
}

/// A key above `last` (none: the first of an empty list) that stays short however many objects
/// are put on top one after another: the next counter after `last`'s first digits.
pub fn after(last: Option<&str>) -> String {
    let Some(last) = last else { return initial(0) };
    // The first WIDTH digits of `last` read as a counter (a shorter key is read padded with 0).
    let n = (0..WIDTH).fold(0u64, |n, i| n * BASE + last.as_bytes().get(i).map_or(0, |c| val(*c)));
    if n + 1 < COUNT_MAX {
        // counted(n + 1) > last: its first WIDTH digits are greater.
        counted(n + 1)
    } else {
        between(Some(last), None)
    }
}

/// A key strictly between `a` (none: before everything) and `b` (none: after everything). `a < b`
/// when both are given.
pub fn between(a: Option<&str>, b: Option<&str>) -> String {
    mid(a.unwrap_or(""), b)
}

fn mid(a: &str, b: Option<&str>) -> String {
    if let Some(b) = b {
        // Share the common prefix (a is read as padded with zeros).
        let n = (0..b.len()).take_while(|i| a.as_bytes().get(*i).copied().unwrap_or(b'0') == b.as_bytes()[*i]).count();
        if n > 0 {
            let a_rest = a.get(n..).unwrap_or("");
            return format!("{}{}", &b[..n], mid(a_rest, Some(&b[n..])));
        }
    }
    let da = a.bytes().next().map_or(0, val);
    let db = b.and_then(|b| b.bytes().next()).map_or(BASE, val);
    if db - da > 1 {
        return (DIGITS[(da + db).div_ceil(2) as usize] as char).to_string();
    }
    // Neighbouring first digits.
    match b {
        Some(b) if b.len() > 1 => b[..1].to_string(),
        _ => format!("{}{}", DIGITS[da as usize] as char, mid(a.get(1..).unwrap_or(""), None)),
    }
}

/// `n` keys in order, all strictly between `a` and `b` (on top of `a` when `b` is none: counted
/// keys one after another).
pub fn spread(a: Option<&str>, b: Option<&str>, n: usize) -> Vec<String> {
    if n == 0 {
        return vec![];
    }
    if b.is_none() {
        let mut out = Vec::with_capacity(n);
        let mut last = a.map(str::to_string);
        for _ in 0..n {
            let k = after(last.as_deref());
            last = Some(k.clone());
            out.push(k);
        }
        return out;
    }
    let m = between(a, b);
    let left = (n - 1) / 2;
    let mut out = spread(a, Some(&m), left);
    out.push(m.clone());
    out.extend(spread(Some(&m), b, n - 1 - left));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_goes_between_any_two_keys() {
        let mut keys = vec![initial(0), initial(1)];
        let mut seed = 7u64;
        for _ in 0..500 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let at = (seed >> 33) as usize % (keys.len() + 1);
            let a = if at == 0 { None } else { Some(keys[at - 1].as_str()) };
            let b = keys.get(at).map(String::as_str);
            let k = if b.is_none() { after(a) } else { between(a, b) };
            assert!(is_key(&k), "{k}");
            assert!(a.is_none_or(|a| a < k.as_str()) && b.is_none_or(|b| k.as_str() < b), "{a:?} {k} {b:?}");
            keys.insert(at, k);
        }
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
    }

    /// Putting objects on top one after another keeps keys short and counted (what meta packs).
    #[test]
    fn keys_on_top_stay_short_and_counted() {
        let mut last = initial(99);
        for i in 0..10_000 {
            let k = after(Some(&last));
            assert!(k > last && k.len() == WIDTH + 1, "{i}: {k}");
            assert_eq!(counter(&k), counter(&last).map(|n| n + 1));
            last = k;
        }
        // From a key made between two others, the next on top is counted again.
        let b = between(Some(&initial(3)), Some(&initial(4)));
        let k = after(Some(&b));
        assert!(k > b && counter(&k).is_some());
    }

    #[test]
    fn initial_keys_sort_like_the_list() {
        let ks: Vec<String> = (0..2000).map(initial).collect();
        assert!(ks.windows(2).all(|w| w[0] < w[1]));
        assert!(ks.iter().all(|k| is_key(k)));
        assert_eq!(counter(&initial(1234)), Some(1234));
    }

    #[test]
    fn spread_makes_n_ordered_keys_inside_the_gap() {
        let a = initial(3);
        let b = initial(4);
        let ks = spread(Some(&a), Some(&b), 10);
        assert_eq!(ks.len(), 10);
        assert!(ks.windows(2).all(|w| w[0] < w[1]) && ks[0] > a && ks[9] < b);
        assert_eq!(spread(None, None, 3).len(), 3);
    }
}
