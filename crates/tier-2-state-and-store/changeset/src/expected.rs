//! `expected.tsv`: the trusted app hash after each height, as celestia-app's
//! `fshdr` writes it from verified headers (`tools/fastsync/internal/expected`).
//!
//! The first line is `# fshdr <verify|forward> chain=<chain id> ...`. Row
//! `h` holds values of header `h+1`, which describe the state after block
//! `h`:
//!
//! ```text
//! height  app_hash  header_hash(h+1)  last_results_hash  validators_hash  next_validators_hash  app_version
//! ```
//!
//! Hashes are upper-case hex. The file may be zstd compressed (`.zst`).
//! Only a file the operator produced from headers they verified is a trust
//! root; never use a downloaded one.

use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// One row of `expected.tsv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The row describes the state after this height.
    pub height: i64,
    /// App hash after `height` (header `height+1`'s `AppHash`).
    pub app_hash: Vec<u8>,
    /// Hash of header `height+1`.
    pub next_header_hash: Vec<u8>,
    /// `LastResultsHash` of header `height+1`.
    pub last_results_hash: Vec<u8>,
    /// `ValidatorsHash` of header `height+1`.
    pub validators_hash: Vec<u8>,
    /// `NextValidatorsHash` of header `height+1`.
    pub next_validators_hash: Vec<u8>,
    /// App version of header `height+1`.
    pub app_version: u64,
}

impl Row {
    /// Parses one data line.
    pub fn parse(line: &str) -> Result<Self, ExpectedError> {
        let bad = |m: String| ExpectedError::Row(line.chars().take(80).collect(), m);
        let cols: Vec<&str> = line.trim_end_matches(['\r', '\n']).split('\t').collect();
        if cols.len() != 7 {
            return Err(bad(format!("want 7 columns, got {}", cols.len())));
        }
        let hex =
            |i: usize| hex::decode(cols[i]).map_err(|e| bad(format!("column {}: {e}", i + 1)));
        let row = Self {
            height: cols[0].parse().map_err(|e| bad(format!("height: {e}")))?,
            app_hash: hex(1)?,
            next_header_hash: hex(2)?,
            last_results_hash: hex(3)?,
            validators_hash: hex(4)?,
            next_validators_hash: hex(5)?,
            app_version: cols[6]
                .parse()
                .map_err(|e| bad(format!("app version: {e}")))?,
        };
        if row.next_header_hash.len() != 32 {
            return Err(bad(format!(
                "header hash must be 32 bytes, got {}",
                row.next_header_hash.len()
            )));
        }
        Ok(row)
    }

    /// Formats the row as a TSV line without the newline.
    #[must_use]
    pub fn to_line(&self) -> String {
        let h = hex::encode_upper;
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            self.height,
            h(&self.app_hash),
            h(&self.next_header_hash),
            h(&self.last_results_hash),
            h(&self.validators_hash),
            h(&self.next_validators_hash),
            self.app_version
        )
    }
}

/// The first line of an `expected.tsv` verified for `chain_id`; `mode` is
/// `verify` or `forward` and `rest` describes the trust root.
#[must_use]
pub fn header_line(mode: &str, chain_id: &str, rest: &str) -> String {
    format!("# fshdr {mode} chain={chain_id} {rest}")
}

/// Reading `expected.tsv` failed.
#[derive(Debug)]
pub enum ExpectedError {
    /// I/O error.
    Io(std::io::Error),
    /// The first line is not a verified header for the chain.
    Header(String),
    /// A malformed row (line prefix, reason).
    Row(String, String),
    /// Rows do not ascend.
    Order(i64, i64),
    /// A height below the previous request.
    Backwards(i64, i64),
}

impl fmt::Display for ExpectedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "expected.tsv: {e}"),
            Self::Header(m) => write!(f, "expected.tsv: {m}"),
            Self::Row(l, m) => write!(f, "expected.tsv: row {l:?}: {m}"),
            Self::Order(r, p) => {
                write!(f, "expected.tsv: row {r} after row {p} (rows must ascend)")
            }
            Self::Backwards(h, p) => {
                write!(f, "expected.tsv: height {h} asked after {p}")
            }
        }
    }
}

impl std::error::Error for ExpectedError {}

impl From<std::io::Error> for ExpectedError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Returns the trusted rows of an `expected.tsv` in ascending height order,
/// holding one row in memory.
pub struct Reader {
    lines: Box<dyn BufRead + Send>,
    cur: Option<Row>,
    asked: i64,
    eof: bool,
    line: String,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reader")
            .field("cur", &self.cur.as_ref().map(|r| r.height))
            .finish_non_exhaustive()
    }
}

impl Reader {
    /// Opens `path` (`.zst` is decompressed) and checks that its first line
    /// says `fshdr` verified it for `chain_id`.
    pub fn open(path: &Path, chain_id: &str) -> Result<Self, ExpectedError> {
        let f = File::open(path)?;
        let lines: Box<dyn BufRead + Send> = if path.extension().is_some_and(|e| e == "zst") {
            Box::new(BufReader::with_capacity(
                1 << 20,
                zstd::stream::read::Decoder::new(f)?,
            ))
        } else {
            Box::new(BufReader::with_capacity(1 << 20, f))
        };
        Self::from_reader(lines, chain_id)
    }

    /// [`Self::open`] over any reader.
    pub fn from_reader(
        mut lines: Box<dyn BufRead + Send>,
        chain_id: &str,
    ) -> Result<Self, ExpectedError> {
        let mut first = String::new();
        lines.read_line(&mut first)?;
        let first = first.trim_end_matches(['\r', '\n']);
        let ok = ["verify", "forward"]
            .iter()
            .any(|m| first.starts_with(&header_line(m, chain_id, "")));
        if !ok {
            return Err(ExpectedError::Header(format!(
                "first line {first:?} is not a verified fshdr header for chain {chain_id:?}"
            )));
        }
        Ok(Self {
            lines,
            cur: None,
            asked: i64::MIN,
            eof: false,
            line: String::new(),
        })
    }

    /// The row for height `h`, `None` when the file has none. Heights must
    /// not go below a previous request.
    pub fn row(&mut self, h: i64) -> Result<Option<&Row>, ExpectedError> {
        if h < self.asked {
            return Err(ExpectedError::Backwards(h, self.asked));
        }
        self.asked = h;
        while !self.eof && self.cur.as_ref().is_none_or(|r| r.height < h) {
            self.line.clear();
            if self.lines.read_line(&mut self.line)? == 0 {
                self.eof = true;
                break;
            }
            let row = Row::parse(&self.line)?;
            if let Some(prev) = &self.cur
                && row.height <= prev.height
            {
                return Err(ExpectedError::Order(row.height, prev.height));
            }
            self.cur = Some(row);
        }
        Ok(self.cur.as_ref().filter(|r| r.height == h))
    }

    /// The trusted app hash after height `h`, `None` when the file has no
    /// row for it.
    pub fn app_hash(&mut self, h: i64) -> Result<Option<Vec<u8>>, ExpectedError> {
        Ok(self.row(h)?.map(|r| r.app_hash.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(h: i64, b: u8) -> Row {
        Row {
            height: h,
            app_hash: vec![b; 32],
            next_header_hash: vec![b ^ 1; 32],
            last_results_hash: vec![],
            validators_hash: vec![3; 32],
            next_validators_hash: vec![4; 32],
            app_version: 1,
        }
    }

    fn reader(text: String) -> Result<Reader, ExpectedError> {
        Reader::from_reader(
            Box::new(std::io::Cursor::new(text.into_bytes())),
            "celestia",
        )
    }

    #[test]
    fn row_round_trips_go_format() {
        // A line as Go's Row.String formats it (%X: upper case, empty
        // LastResultsHash as an empty column).
        let line = format!(
            "7\t{}\t{}\t\t{}\t{}\t3",
            "AB".repeat(32),
            "CD".repeat(32),
            "03".repeat(32),
            "04".repeat(32)
        );
        let r = Row::parse(&line).expect("parse");
        assert_eq!(r.height, 7);
        assert_eq!(r.app_hash, vec![0xAB; 32]);
        assert!(r.last_results_hash.is_empty());
        assert_eq!(r.app_version, 3);
        assert_eq!(r.to_line(), line);
    }

    #[test]
    fn refuses_a_file_not_verified_for_the_chain() {
        let rows = format!("{}\n", row(1, 1).to_line());
        assert!(reader(format!("# fshdr headers chain=celestia\n{rows}")).is_err());
        assert!(
            reader(format!(
                "{}\n{rows}",
                header_line("verify", "mocha-4", "anchor=9")
            ))
            .is_err()
        );
        assert!(
            reader(format!(
                "{}\n{rows}",
                header_line("verify", "celestia", "anchor=9")
            ))
            .is_ok()
        );
        assert!(
            reader(format!(
                "{}\n{rows}",
                header_line("forward", "celestia", "x")
            ))
            .is_ok()
        );
    }

    #[test]
    fn finds_rows_in_ascending_order_and_reports_gaps() {
        let text = format!(
            "{}\n{}\n{}\n{}\n",
            header_line("verify", "celestia", ""),
            row(1, 1).to_line(),
            row(2, 2).to_line(),
            row(4, 4).to_line()
        );
        let mut r = reader(text).expect("open");
        assert_eq!(r.app_hash(1).expect("1"), Some(vec![1; 32]));
        assert_eq!(r.app_hash(2).expect("2"), Some(vec![2; 32]));
        assert_eq!(r.app_hash(3).expect("3"), None);
        assert_eq!(r.app_hash(4).expect("4"), Some(vec![4; 32]));
        assert_eq!(r.app_hash(5).expect("5"), None);
        assert!(matches!(r.app_hash(4), Err(ExpectedError::Backwards(4, 5))));
    }

    #[test]
    fn refuses_rows_out_of_order() {
        let text = format!(
            "{}\n{}\n{}\n",
            header_line("verify", "celestia", ""),
            row(2, 2).to_line(),
            row(2, 3).to_line()
        );
        let mut r = reader(text).expect("open");
        assert!(r.app_hash(2).is_ok());
        assert!(matches!(r.app_hash(3), Err(ExpectedError::Order(2, 2))));
    }
}
