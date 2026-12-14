//! Parsing of E1.31 (sACN, ANSI E1.31-2018) data packets.
//!
//! Only what OpenRGB sends is accepted: a data packet with DMX start code 0. Synchronisation and
//! discovery packets, preview data and anything malformed are dropped.

/// The UDP port E1.31 uses.
pub const PORT: u16 = 5568;

const ACN_PACKET_IDENTIFIER: &[u8; 12] = b"ASC-E1.17\0\0\0";
const VECTOR_ROOT_E131_DATA: u32 = 0x0000_0004;
const VECTOR_E131_DATA_PACKET: u32 = 0x0000_0002;
const VECTOR_DMP_SET_PROPERTY: u8 = 0x02;
const DMP_ADDRESS_AND_DATA_TYPE: u8 = 0xA1;
/// Options bit: the data is for a visualiser, not for the lights.
const OPTION_PREVIEW_DATA: u8 = 0x40;
/// Options bit: the source is going away and the data is not to be shown.
const OPTION_STREAM_TERMINATED: u8 = 0x20;
/// Ordinary DMX levels. Other start codes carry other kinds of data.
const DMX_START_CODE: u8 = 0x00;

/// Offset of the start code: everything before it is the three headers.
const START_CODE_OFFSET: usize = 125;

/// The levels of one universe, as a data packet carried them.
#[derive(Debug, PartialEq, Eq)]
pub struct DmxFrame<'a> {
    pub universe: u16,
    /// Channel 1 first. DMX numbers channels from 1, so `slots[0]` is channel 1.
    pub slots: &'a [u8],
}

/// Reads a data packet, or `None` for anything that is not one the lights should show.
pub fn parse(packet: &[u8]) -> Option<DmxFrame<'_>> {
    if packet.len() <= START_CODE_OFFSET {
        return None;
    }
    let u16_at = |offset: usize| u16::from_be_bytes([packet[offset], packet[offset + 1]]);
    let u32_at = |offset: usize| {
        u32::from_be_bytes([
            packet[offset],
            packet[offset + 1],
            packet[offset + 2],
            packet[offset + 3],
        ])
    };

    // Root layer: preamble size, postamble size, packet identifier, vector.
    if u16_at(0) != 0x0010
        || u16_at(2) != 0x0000
        || &packet[4..16] != ACN_PACKET_IDENTIFIER
        || u32_at(18) != VECTOR_ROOT_E131_DATA
    {
        return None;
    }
    // Framing layer.
    if u32_at(40) != VECTOR_E131_DATA_PACKET
        || packet[112] & (OPTION_PREVIEW_DATA | OPTION_STREAM_TERMINATED) != 0
    {
        return None;
    }
    let universe = u16_at(113);
    // DMP layer.
    if packet[117] != VECTOR_DMP_SET_PROPERTY
        || packet[118] != DMP_ADDRESS_AND_DATA_TYPE
        || u16_at(119) != 0
        || u16_at(121) != 1
    {
        return None;
    }
    // The property count includes the start code.
    let count = usize::from(u16_at(123));
    if count == 0 || START_CODE_OFFSET + count > packet.len() {
        return None;
    }
    if packet[START_CODE_OFFSET] != DMX_START_CODE {
        return None;
    }

    Some(DmxFrame {
        universe,
        slots: &packet[START_CODE_OFFSET + 1..START_CODE_OFFSET + count],
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A data packet as the E1.31 standard lays it out, the way libe131 (which OpenRGB uses) builds
    /// it.
    pub(crate) fn packet(universe: u16, options: u8, slots: &[u8]) -> Vec<u8> {
        let count = u16::try_from(slots.len() + 1).expect("fits");
        let mut packet = vec![0u8; START_CODE_OFFSET + 1];
        packet[0..2].copy_from_slice(&0x0010u16.to_be_bytes());
        packet[4..16].copy_from_slice(ACN_PACKET_IDENTIFIER);
        packet[18..22].copy_from_slice(&VECTOR_ROOT_E131_DATA.to_be_bytes());
        packet[40..44].copy_from_slice(&VECTOR_E131_DATA_PACKET.to_be_bytes());
        packet[44..51].copy_from_slice(b"OpenRGB");
        packet[108] = 100;
        packet[112] = options;
        packet[113..115].copy_from_slice(&universe.to_be_bytes());
        packet[117] = VECTOR_DMP_SET_PROPERTY;
        packet[118] = DMP_ADDRESS_AND_DATA_TYPE;
        packet[121..123].copy_from_slice(&1u16.to_be_bytes());
        packet[123..125].copy_from_slice(&count.to_be_bytes());
        packet[START_CODE_OFFSET] = DMX_START_CODE;
        packet.extend_from_slice(slots);
        packet
    }

    #[test]
    fn a_data_packet_yields_its_universe_and_levels() {
        let raw = packet(7, 0, &[255, 0, 128, 1, 2, 3]);
        assert_eq!(
            parse(&raw),
            Some(DmxFrame {
                universe: 7,
                slots: &[255, 0, 128, 1, 2, 3],
            })
        );
    }

    #[test]
    fn a_full_universe_is_read_whole() {
        let slots = [9u8; 512];
        let raw = packet(1, 0, &slots);
        assert_eq!(parse(&raw).map(|frame| frame.slots.len()), Some(512));
    }

    #[test]
    fn preview_and_terminated_streams_are_not_shown() {
        assert_eq!(parse(&packet(1, OPTION_PREVIEW_DATA, &[1, 2, 3])), None);
        assert_eq!(
            parse(&packet(1, OPTION_STREAM_TERMINATED, &[1, 2, 3])),
            None
        );
    }

    #[test]
    fn another_start_code_is_not_levels() {
        let mut raw = packet(1, 0, &[1, 2, 3]);
        raw[START_CODE_OFFSET] = 0xDD;
        assert_eq!(parse(&raw), None);
    }

    #[test]
    fn a_count_past_the_end_is_rejected() {
        let mut raw = packet(1, 0, &[1, 2, 3]);
        raw.truncate(raw.len() - 1);
        assert_eq!(parse(&raw), None);
    }

    #[test]
    fn anything_that_is_not_e131_is_rejected() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[0u8; 200]), None);

        let mut wrong_identifier = packet(1, 0, &[1, 2, 3]);
        wrong_identifier[4] = b'X';
        assert_eq!(parse(&wrong_identifier), None);

        // A synchronisation packet has another framing vector.
        let mut sync = packet(1, 0, &[1, 2, 3]);
        sync[40..44].copy_from_slice(&0x0000_0001u32.to_be_bytes());
        assert_eq!(parse(&sync), None);
    }
}
