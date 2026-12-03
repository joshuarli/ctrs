use hickory_proto::op::Query;
use hickory_proto::serialize::binary::{BinDecodable, BinDecoder, BinEncodable, BinEncoder};

#[derive(Debug)]
pub struct Question {
    pub name: String,
    pub record_type: u16,
    pub end: usize,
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
    Some(Question { name, record_type: question.query_type().into(), end })
}
