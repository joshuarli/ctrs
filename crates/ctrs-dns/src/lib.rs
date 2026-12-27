use std::net::IpAddr;

use hickory_proto::op::{Message, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, Record};
use hickory_proto::rr::rdata::{A, AAAA, PTR};
use hickory_proto::serialize::binary::{BinDecodable, BinDecoder, BinEncodable, BinEncoder};

#[derive(Debug)]
pub struct Question {
    pub name: String,
    pub record_type: u16,
    pub end: usize,
    query: Query,
}

pub fn parse_question(packet: &[u8]) -> Option<Question> {
    if u16::from_be_bytes(packet.get(4..6)?.try_into().ok()?) != 1 {
        return None;
    }
    let mut decoder = BinDecoder::new(packet.get(12..)?);
    let question = Query::read(&mut decoder).ok()?;
    let end = 12 + decoder.index();
    let mut encoded_name = Vec::new();
    question.name().emit(&mut BinEncoder::new(&mut encoded_name)).ok()?;
    if packet.get(12..end.checked_sub(4)?)? != encoded_name {
        return None;
    }
    let name = question.name().iter().map(|label| String::from_utf8_lossy(label).to_ascii_lowercase()).collect::<Vec<_>>().join(".");
    Some(Question { name, record_type: question.query_type().into(), end, query: question })
}

/// The answer to `question` with `addresses`, as many as fit in `limit`
/// bytes: with fewer than all it says so (TC), and the client asks again
/// over TCP.
pub fn answer(question: &Question, id: u16, addresses: impl IntoIterator<Item = IpAddr>, ttl: u32, limit: usize) -> Option<Vec<u8>> {
    let records = addresses.into_iter().map(|address| match address {
        IpAddr::V4(ip) => RData::A(A(ip)),
        IpAddr::V6(ip) => RData::AAAA(AAAA(ip)),
    });
    respond(question, id, records.collect(), ttl, limit)
}

/// The answer to `question`, a reverse lookup, with `name`.
pub fn pointer(question: &Question, id: u16, name: &str, ttl: u32, limit: usize) -> Option<Vec<u8>> {
    let name = Name::from_labels(name.split('.').map(str::as_bytes)).ok()?;
    respond(question, id, vec![RData::PTR(PTR(name))], ttl, limit)
}

fn respond(question: &Question, id: u16, mut records: Vec<RData>, ttl: u32, limit: usize) -> Option<Vec<u8>> {
    let all = records.len();
    loop {
        let mut message = Message::response(id, OpCode::Query);
        message.metadata.recursion_desired = true;
        message.metadata.recursion_available = true;
        message.metadata.truncation = records.len() < all;
        message.add_query(question.query.clone());
        for data in &records {
            message.add_answer(Record::from_rdata(question.query.name().clone(), ttl, data.clone()));
        }
        let bytes = message.to_vec().ok()?;
        if bytes.len() <= limit || records.is_empty() {
            return Some(bytes);
        }
        records.truncate((records.len() * limit / bytes.len()).min(records.len() - 1));
    }
}

/// The address a reverse lookup's `name` asks for.
pub fn reverse_address(name: &str) -> Option<IpAddr> {
    if let Some(v4) = name.strip_suffix(".in-addr.arpa") {
        let mut octets: Vec<&str> = v4.split('.').collect();
        octets.reverse();
        return octets.join(".").parse().ok().map(IpAddr::V4);
    }
    let digits: Vec<&str> = name.strip_suffix(".ip6.arpa")?.split('.').collect();
    if digits.len() != 32 || digits.iter().any(|d| d.len() != 1) {
        return None;
    }
    let hex: String = digits.into_iter().rev().collect();
    u128::from_str_radix(&hex, 16).ok().map(|ip| IpAddr::V6(ip.into()))
}

/// How long an answer to `query` over UDP may be: 512 bytes, or what its
/// EDNS record says. `question_end` is [`Question::end`].
pub fn udp_limit(query: &[u8], question_end: usize) -> usize {
    // The root's name, type OPT (41), then the size where a class would be.
    match query.get(question_end..question_end + 5) {
        Some([0, 0, 41, high, low]) => usize::from(u16::from_be_bytes([*high, *low])).max(512),
        _ => 512,
    }
}

/// `reply` for a client that takes `limit` bytes over UDP: as it is, or
/// only its question marked as cut short, and the client asks over TCP.
pub fn fit(mut reply: Vec<u8>, question_end: usize, limit: usize) -> Vec<u8> {
    if reply.len() > limit && reply.len() >= question_end && question_end >= 12 {
        reply.truncate(question_end);
        reply[2] |= 2;
        reply[6..12].fill(0);
    }
    reply
}

pub fn servfail(packet: &[u8]) -> Option<Vec<u8>> {
    let id = u16::from_be_bytes(packet.get(..2)?.try_into().ok()?);
    let flags = *packet.get(2)?;
    packet.get(..12)?;
    let mut message = Message::error_msg(id, OpCode::from_u8((flags >> 3) & 15), ResponseCode::ServFail);
    message.metadata.recursion_desired = flags & 1 != 0;
    message.metadata.recursion_available = true;
    if let Some(question) = parse_question(packet) {
        message.add_query(question.query);
    }
    message.to_vec().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut q = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&[0, 1]);
        q
    }

    #[test]
    fn an_answer_that_does_not_fit_says_so() {
        let q = query("web", 1);
        let question = parse_question(&q).unwrap();
        let ips = || (0..200u8).map(|n| IpAddr::from([10, 0, 0, n]));
        let all = answer(&question, 7, ips(), 600, 65_535).unwrap();
        assert_eq!((all[2] & 2, u16::from_be_bytes([all[6], all[7]])), (0, 200));
        let some = answer(&question, 7, ips(), 600, 512).unwrap();
        let n = u16::from_be_bytes([some[6], some[7]]) as usize;
        assert!(some.len() <= 512 && n > 20, "{n} answers in {} bytes", some.len());
        assert_eq!(some[2] & 2, 2);

        assert_eq!(udp_limit(&q, question.end), 512);
        let mut edns = q.clone();
        edns.extend_from_slice(&[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);
        assert_eq!(udp_limit(&edns, question.end), 1232);
        edns[question.end + 3] = 0;
        assert_eq!(udp_limit(&edns, question.end), 512, "a size below 512 counts as 512");

        assert_eq!(fit(all.clone(), question.end, 4096), all);
        let cut = fit(all, question.end, 1232);
        assert_eq!((cut.len(), cut[2] & 2, &cut[4..12]), (q.len(), 2, &[0, 1, 0, 0, 0, 0, 0, 0][..]));
    }

    #[test]
    fn reverse_lookups_name_an_address() {
        assert_eq!(reverse_address("3.0.18.172.in-addr.arpa"), Some(IpAddr::from([172, 18, 0, 3])));
        let six = "2.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.1.0.0.0.0.0.d.f.ip6.arpa";
        assert_eq!(reverse_address(six), Some("fd00:1::2".parse().unwrap()));
        for not_one in ["0.18.172.in-addr.arpa", "a.0.18.172.in-addr.arpa", "in-addr.arpa", "example.com", "2.0.ip6.arpa", "22.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.1.0.0.0.0.0.d.f.ip6.arpa"] {
            assert_eq!(reverse_address(not_one), None, "{not_one}");
        }
        let q = query("3.0.18.172.in-addr.arpa", 12);
        let r = pointer(&parse_question(&q).unwrap(), 7, "web.app_default", 600, 512).unwrap();
        assert!(r.ends_with(b"\x03web\x0bapp_default\0"));
    }
}
