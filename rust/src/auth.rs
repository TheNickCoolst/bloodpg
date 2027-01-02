//! Who may connect: SCRAM-SHA-256 (RFC 5802 and RFC 7677) as PostgreSQL uses it.
//!
//! Users are in a file with a line `name:password` or `name:SCRAM-SHA-256$...` for each. The second form is what
//! PostgreSQL keeps in `pg_authid.rolpassword`; it does not reveal the password. The cryptography comes from AWS-LC.

use std::num::NonZeroU32;
use std::path::Path;

use aws_lc_rs::{digest, hmac, pbkdf2};
use subtle::ConstantTimeEq;

use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::hash::Map;
use crate::live::random_bytes;

const ITERATIONS: u32 = 4096;
/// Nobody needs more, and a file with a higher number would make logins slow.
const MOST_ITERATIONS: u32 = 10_000_000;

type Hash = [u8; 32];

/// What the server knows about a password: enough to check it, but not enough to log in with it.
#[derive(Clone, Debug)]
pub struct Verifier {
    iterations: u32,
    salt: Vec<u8>,
    stored_key: Hash,
    server_key: Hash,
}

fn sign(key: &[u8], data: &[u8]) -> Hash {
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data);
    let mut out = [0; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

fn sha256(data: &[u8]) -> Hash {
    let mut out = [0; 32];
    out.copy_from_slice(digest::digest(&digest::SHA256, data).as_ref());
    out
}

const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len().div_ceil(3) * 4);
    for part in raw.chunks(3) {
        let n = part.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            let letter = LETTERS[(n >> (18 - 6 * i) & 63) as usize];
            out.push(if i <= part.len() { char::from(letter) } else { '=' });
        }
    }
    out
}

fn unbase64(s: &str) -> Option<Vec<u8>> {
    let s = s.as_bytes();
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let data = s.strip_suffix(b"==").or(s.strip_suffix(b"=")).unwrap_or(s);
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    for part in data.chunks(4) {
        let mut n = 0u32;
        for b in part {
            n = n << 6 | LETTERS.iter().position(|l| l == b)? as u32;
        }
        n <<= 6 * (4 - part.len());
        out.extend_from_slice(&n.to_be_bytes()[1..part.len()]);
    }
    Some(out)
}

impl Verifier {
    pub fn of_password(password: &str, salt: &[u8]) -> Verifier {
        let mut salted = [0; 32];
        let n = NonZeroU32::new(ITERATIONS).unwrap_or(NonZeroU32::MIN);
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, n, salt, password.as_bytes(), &mut salted);
        Verifier {
            iterations: ITERATIONS,
            salt: salt.to_vec(),
            stored_key: sha256(&sign(&salted, b"Client Key")),
            server_key: sign(&salted, b"Server Key"),
        }
    }

    /// `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`
    pub fn to_text(&self) -> String {
        let (salt, stored, server) = (base64(&self.salt), base64(&self.stored_key), base64(&self.server_key));
        format!("SCRAM-SHA-256${}:{salt}${stored}:{server}", self.iterations)
    }

    pub fn parse(s: &str) -> Option<Verifier> {
        let (head, keys) = s.strip_prefix("SCRAM-SHA-256$")?.split_once('$')?;
        let (n, salt) = head.split_once(':')?;
        let (stored, server) = keys.split_once(':')?;
        let iterations = n.parse().ok().filter(|n| (1..=MOST_ITERATIONS).contains(n))?;
        let salt = unbase64(salt).filter(|s| !s.is_empty())?;
        let hash = |s: &str| unbase64(s).and_then(|h| Hash::try_from(h).ok());
        Some(Verifier { iterations, salt, stored_key: hash(stored)?, server_key: hash(server)? })
    }
}

/// Everybody who may log in.
#[derive(Clone, Debug)]
pub struct Users {
    users: Map<String, Verifier>,
    /// For made-up salts.
    secret: Hash,
}

impl Users {
    /// Read a password file. Empty lines and lines that begin with `#` do not count.
    pub fn parse(text: &str) -> Res<Users> {
        let mut users = Map::default();
        for (i, line) in text.lines().enumerate() {
            let n = i + 1;
            if line.trim_ascii().is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((name, secret)) = line.split_once(':') else {
                fail!("F0000", "line {n} of the password file is not `name:password`");
            };
            let name = name.trim_ascii();
            if name.is_empty() || secret.is_empty() {
                fail!("F0000", "line {n} of the password file has an empty name or password");
            }
            let v = if secret.starts_with("SCRAM-SHA-256$") {
                match Verifier::parse(secret) {
                    Some(v) => v,
                    None => fail!("F0000", "line {n} of the password file has a damaged SCRAM-SHA-256 value"),
                }
            } else {
                Verifier::of_password(secret, &random_bytes::<16>()?)
            };
            if users.insert(name.to_owned(), v).is_some() {
                fail!("F0000", "line {n} of the password file repeats a name");
            }
        }
        if users.is_empty() {
            fail!("F0000", "the password file has no users");
        }
        Ok(Users { users, secret: random_bytes()? })
    }

    /// Read a file that nobody else may read.
    pub fn read(path: &Path) -> Res<Users> {
        crate::disk::check_private(path)?;
        match std::fs::read_to_string(path) {
            Ok(text) => Users::parse(&text),
            Err(_) => fail!("58P01", "cannot read \"{}\"", path.display()),
        }
    }

    /// Who may log in, in the order of the alphabet.
    pub fn names(&self) -> Vec<String> {
        let mut all: Vec<String> = self.users.keys().cloned().collect();
        all.sort_unstable();
        all
    }

    pub fn has(&self, name: &str) -> bool {
        self.users.contains_key(name)
    }
}

/// The name of the method, and the one that also shows that nobody sits in the middle of the encrypted connection.
pub const SCRAM: &str = "SCRAM-SHA-256";
pub const SCRAM_PLUS: &str = "SCRAM-SHA-256-PLUS";
/// The client ties its password to the certificate that it sees.
const END_POINT: &str = "p=tls-server-end-point,,";

/// One login. The first message of the client starts it, and the second one ends it.
pub struct Scram {
    known: bool,
    v: Verifier,
    nonce: String,
    first_bare: String,
    server_first: String,
    /// What the client has to repeat in its second message.
    binding: String,
    /// The hash of the certificate of this connection, if it was offered to tie the login to it.
    end_point: Option<Vec<u8>>,
}

fn bad(what: &str) -> PgError {
    pg_err("08P01", format!("malformed SCRAM message: {what}"))
}

/// The value of an attribute in `r=...,s=...`.
fn attribute<'a>(msg: &'a str, key: &str) -> Option<&'a str> {
    msg.split(',').find_map(|p| p.strip_prefix(key)?.strip_prefix('='))
}

impl Scram {
    /// An unknown user goes through the same steps with a made-up salt, which is the same every time. So nobody can tell
    /// if a name exists.
    pub fn new(users: &Users, user: &str, end_point: Option<Vec<u8>>) -> Res<Scram> {
        let (known, v) = match users.users.get(user) {
            Some(v) => (true, v.clone()),
            None => {
                let salt = sign(&users.secret, user.as_bytes())[..16].to_vec();
                (false, Verifier { iterations: ITERATIONS, salt, stored_key: [0; 32], server_key: [0; 32] })
            }
        };
        let nonce = base64(&random_bytes::<18>()?);
        let empty = String::new;
        Ok(Scram { known, v, nonce, first_bare: empty(), server_first: empty(), binding: empty(), end_point })
    }

    /// The answer to the first message of the client, which has chosen `method`.
    pub fn begin(&mut self, method: &str, msg: &str) -> Res<String> {
        let plus = method == SCRAM_PLUS;
        let rest = match (&self.end_point, plus) {
            (Some(_), true) => match msg.strip_prefix(END_POINT) {
                Some(bare) => format!(",{bare}"),
                None => fail!("08P01", "unsupported SCRAM channel binding"),
            },
            (None, true) => fail!("08P01", "channel binding needs an encrypted connection"),
            // It would have taken the other method if somebody in the middle had not hidden it.
            (Some(_), false) if msg.starts_with("y,") => {
                fail!("28000", "the client supports channel binding but thinks that the server does not")
            }
            _ => match msg.strip_prefix("n,").or(msg.strip_prefix("y,")) {
                Some(rest) => rest.to_owned(),
                None => return Err(bad("unknown header")),
            },
        };
        let Some((name, bare)) = rest.split_once(',') else { return Err(bad("no header")) };
        // PostgreSQL does not support an authorization name that differs from the user either.
        if !name.is_empty() {
            fail!("0A000", "SCRAM authorization names are not supported");
        }
        if bare.starts_with("m=") {
            fail!("0A000", "this SCRAM extension is not supported");
        }
        self.binding = match &self.end_point {
            Some(hash) if plus => base64(&[END_POINT.as_bytes(), hash].concat()),
            _ => base64(&msg.as_bytes()[..3]),
        };
        bare.clone_into(&mut self.first_bare);
        let Some(theirs) = attribute(bare, "r") else { return Err(bad("no nonce")) };
        if theirs.is_empty() || theirs.len() > 1024 {
            return Err(bad("nonce"));
        }
        self.nonce.insert_str(0, theirs);
        self.server_first = format!("r={},s={},i={}", self.nonce, base64(&self.v.salt), self.v.iterations);
        Ok(self.server_first.clone())
    }

    /// The answer to the second message; `None` if the password is wrong.
    pub fn finish(&self, msg: &str) -> Res<Option<String>> {
        let Some((without, proof)) = msg.rsplit_once(",p=") else { return Err(bad("no proof")) };
        let binding = attribute(without, "c").ok_or_else(|| bad("no channel binding"))?;
        let nonce = attribute(without, "r").ok_or_else(|| bad("no nonce"))?;
        if binding != self.binding {
            return Err(bad("channel binding does not match"));
        }
        if nonce != self.nonce {
            return Err(bad("nonce does not match"));
        }
        let Some(proof) = unbase64(proof).and_then(|p| Hash::try_from(p).ok()) else { return Err(bad("proof")) };
        let auth = format!("{},{},{without}", self.first_bare, self.server_first);
        let mut key = sign(&self.v.stored_key, auth.as_bytes());
        key.iter_mut().zip(proof).for_each(|(k, p)| *k ^= p);
        // How long this takes does not tell how much of it is right.
        let right: bool = sha256(&key).ct_eq(&self.v.stored_key).into();
        if !right || !self.known {
            return Ok(None);
        }
        Ok(Some(format!("v={}", base64(&sign(&self.v.server_key, auth.as_bytes())))))
    }
}

/// The side of a login that the client has: this server logs in to the one that it follows.
pub struct ScramClient {
    password: String,
    header: String,
    first_bare: String,
    nonce: String,
    /// What the other server has to prove.
    signature: String,
}

impl ScramClient {
    /// `end_point`: the hash of the certificate of the other server, if it offers to tie the login to it.
    pub fn new(password: &str, end_point: Option<&[u8]>) -> Res<(ScramClient, String)> {
        let nonce = base64(&random_bytes::<18>()?);
        let first_bare = format!("n=,r={nonce}");
        let (gs2, header) = match end_point {
            Some(hash) => (END_POINT, base64(&[END_POINT.as_bytes(), hash].concat())),
            None => ("n,,", base64(b"n,,")),
        };
        let first = format!("{gs2}{first_bare}");
        let c = ScramClient { password: password.to_owned(), header, first_bare, nonce, signature: String::new() };
        Ok((c, first))
    }

    /// The answer to the first message of the server.
    pub fn answer(&mut self, msg: &str) -> Res<String> {
        let part = |key| attribute(msg, key).ok_or_else(|| bad("the server leaves something out"));
        let (nonce, salt, n) = (part("r")?, part("s")?, part("i")?);
        if !nonce.starts_with(&self.nonce) || nonce.len() == self.nonce.len() {
            return Err(bad("nonce does not match"));
        }
        let salt = unbase64(salt).ok_or_else(|| bad("salt"))?;
        let n = n.parse().ok().filter(|n| *n <= MOST_ITERATIONS).and_then(NonZeroU32::new);
        let mut salted = [0; 32];
        let n = n.ok_or_else(|| bad("number of iterations"))?;
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, n, &salt, self.password.as_bytes(), &mut salted);
        let mut key = sign(&salted, b"Client Key");
        let without = format!("c={},r={nonce}", self.header);
        let auth = format!("{},{msg},{without}", self.first_bare);
        let proof = sign(&sha256(&key), auth.as_bytes());
        key.iter_mut().zip(proof).for_each(|(k, p)| *k ^= p);
        self.signature = base64(&sign(&sign(&salted, b"Server Key"), auth.as_bytes()));
        Ok(format!("{without},p={}", base64(&key)))
    }

    /// Does the last message of the server prove that it knows the password as well?
    pub fn is_proven(&self, msg: &str) -> bool {
        let theirs = attribute(msg, "v").unwrap_or("");
        !self.signature.is_empty() && theirs.as_bytes().ct_eq(self.signature.as_bytes()).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides() {
        let users = Users::parse("anna:secret").unwrap();
        let hash = [7u8; 32];
        for (method, offered, used) in
            [(SCRAM, None, None), (SCRAM_PLUS, Some(hash.to_vec()), Some(hash)), (SCRAM, Some(hash.to_vec()), None)]
        {
            let login = |password: &str| {
                let mut s = Scram::new(&users, "anna", offered.clone()).unwrap();
                let (mut c, first) = ScramClient::new(password, used.as_ref().map(|h| &h[..])).unwrap();
                let last = c.answer(&s.begin(method, &first).unwrap()).unwrap();
                s.finish(&last).unwrap().map(|m| c.is_proven(&m) && !c.is_proven("v=AAAA"))
            };
            assert_eq!((login("secret"), login("Secret")), (Some(true), None));
        }
        // Another certificate: somebody is in the middle.
        let mut s = Scram::new(&users, "anna", Some(hash.to_vec())).unwrap();
        let (mut c, first) = ScramClient::new("secret", Some(&[8; 32])).unwrap();
        let last = c.answer(&s.begin(SCRAM_PLUS, &first).unwrap()).unwrap();
        assert!(s.finish(&last).is_err());
        // A client that was made to believe that there is no such method.
        let mut s = Scram::new(&users, "anna", Some(hash.to_vec())).unwrap();
        assert_eq!(s.begin(SCRAM, "y,,n=,r=abc").unwrap_err().code, "28000");
        let mut s = Scram::new(&users, "anna", None).unwrap();
        assert!(s.begin(SCRAM_PLUS, &first).is_err() && s.begin(SCRAM, &first).is_err());
        assert!(s.begin(SCRAM, "y,,n=,r=abc").is_ok());
    }

    #[test]
    fn base64_of_rfc_4648() {
        for (raw, s) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(raw.as_bytes()), s);
            assert_eq!(unbase64(s).unwrap(), raw.as_bytes());
        }
        assert!(unbase64("Zg=").is_none() && unbase64("Z*==").is_none());
    }

    /// The example in RFC 7677, section 3.
    #[test]
    fn the_exchange_of_rfc_7677() {
        let salt = unbase64("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let mut s = Scram {
            known: true,
            v: Verifier::of_password("pencil", &salt),
            nonce: "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0".into(),
            first_bare: String::new(),
            server_first: String::new(),
            binding: String::new(),
            end_point: None,
        };
        let first = s.begin(SCRAM, "n,,n=user,r=rOprNGfwEbeRWgbNEkqO").unwrap();
        assert_eq!(first, "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096");
        let last = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
                    p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
        assert_eq!(s.finish(last).unwrap().unwrap(), "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=");
        assert!(s.finish(&last.replace("dHzb", "dHzc")).unwrap().is_none());
        assert!(s.finish("c=biws,r=other,p=AAAA").is_err());
        s.known = false;
        assert!(s.finish(last).unwrap().is_none());
    }

    #[test]
    fn password_files() {
        let u = Users::parse("# users\n\nanna:secret: with colon\nbert:x\r\n").unwrap();
        assert!(u.has("anna") && u.has("bert") && !u.has("carl"));
        let v = u.users["anna"].to_text();
        assert_eq!(Verifier::parse(&v).unwrap().to_text(), v);
        for bad in ["", "no colon", ":x", "a:", "a:1\na:2", "a:SCRAM-SHA-256$0:x$y:z"] {
            assert_eq!(Users::parse(bad).unwrap_err().code, "F0000", "{bad}");
        }
        // The same salt every time for a name that does not exist.
        let first = || Scram::new(&u, "carl", None).unwrap().begin(SCRAM, "n,,n=,r=abc").unwrap();
        let salt = || first().split(",s=").nth(1).unwrap().to_owned();
        assert_eq!(salt(), salt());
    }
}
