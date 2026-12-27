use std::io::Write;
use serde_json::Value;

pub fn write_frame(writer: &mut impl Write, msg: &Value) -> std::io::Result<()> {
    let data = msg.to_string().into_bytes();
    let mut header = [0u8; 4];
    let len_bytes = (data.len() as u32).to_le_bytes();
    header.copy_from_slice(&len_bytes);
    writer.write_all(&header)?;
    writer.write_all(&data)?;
    writer.flush()
}
