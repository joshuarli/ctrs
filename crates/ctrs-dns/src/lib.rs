use std::net::IpAddr;

use hickory_proto::op::{Message, OpCode, Query, ResponseCode};
use hickory_proto::rr::{RData, Record};
use hickory_proto::rr::rdata::{A, AAAA};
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

pub fn answer(question: &Question, id: u16, addresses: impl IntoIterator<Item = IpAddr>, ttl: u32) -> Option<Vec<u8>> {
    let mut message = Message::response(id, OpCode::Query);
    message.metadata.recursion_desired = true;
    message.metadata.recursion_available = true;
    message.add_query(question.query.clone());
    for address in addresses {
        let data = match address {
            IpAddr::V4(ip) => RData::A(A(ip)),
            IpAddr::V6(ip) => RData::AAAA(AAAA(ip)),
        };
        message.add_answer(Record::from_rdata(question.query.name().clone(), ttl, data));
    }
    message.to_vec().ok()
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
