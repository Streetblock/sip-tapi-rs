use std::collections::VecDeque;

use super::RtpPacket;

const DIGITS: &[u8] = b"0123456789*#ABCD";
const END_BIT: u8 = 0x80;
const RECENT_EVENTS: usize = 64;

#[derive(PartialEq, Eq)]
struct EventKey {
    ssrc: u32,
    timestamp: u32,
    code: u8,
}

#[derive(Default)]
pub(super) struct DtmfReceiver {
    finished: VecDeque<EventKey>,
}

impl DtmfReceiver {
    pub(super) fn receive<'a>(
        &'a mut self,
        packet: &'a RtpPacket,
        events: u16,
    ) -> impl Iterator<Item = char> + 'a {
        let payload = packet.payload.as_ref();
        let reports = if payload.len().is_multiple_of(4) {
            payload
        } else {
            &[]
        };
        let mut start = packet.header.timestamp;
        reports.chunks_exact(4).filter_map(move |report| {
            let code = report[0];
            let duration = u16::from_be_bytes([report[2], report[3]]);
            let timestamp = start;
            // Contiguous packed events start immediately after the previous duration.
            start = start.wrapping_add(u32::from(duration));

            let digit = char::from(*DIGITS.get(usize::from(code))?);
            if report[1] & END_BIT == 0 || duration == 0 || events & (1 << code) == 0 {
                return None;
            }

            // Retransmissions share the start timestamp but increment the sequence number.
            let key = EventKey {
                ssrc: packet.header.ssrc,
                timestamp,
                code,
            };
            if self.finished.contains(&key) {
                return None;
            }
            if self.finished.len() == RECENT_EVENTS {
                self.finished.pop_front();
            }
            self.finished.push_back(key);
            Some(digit)
        })
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use webrtc::rtp::header::Header;

    use super::*;

    fn packet(
        ssrc: u32,
        timestamp: u32,
        sequence_number: u16,
        payload: &'static [u8],
    ) -> RtpPacket {
        RtpPacket {
            header: Header {
                ssrc,
                timestamp,
                sequence_number,
                ..Default::default()
            },
            payload: Bytes::from_static(payload),
        }
    }

    #[test]
    fn suppresses_repeated_and_reordered_reports_for_each_press() {
        let mut receiver = DtmfReceiver::default();
        let end = &[11, END_BIT, 3, 32];
        assert_eq!(
            receiver.receive(&packet(7, 1000, 4, end), u16::MAX).next(),
            Some('#')
        );
        assert_eq!(
            receiver.receive(&packet(7, 1000, 5, end), u16::MAX).next(),
            None
        );
        assert_eq!(
            receiver.receive(&packet(7, 2200, 11, end), u16::MAX).next(),
            Some('#')
        );
        assert_eq!(
            receiver.receive(&packet(7, 1000, 6, end), u16::MAX).next(),
            None
        );
        assert_eq!(
            receiver.receive(&packet(7, 2200, 12, end), u16::MAX).next(),
            None
        );
        assert_eq!(
            receiver.receive(&packet(8, 2200, 1, end), u16::MAX).next(),
            Some('#')
        );
    }

    #[test]
    fn deduplicates_packed_events_against_separate_end_reports() {
        let mut receiver = DtmfReceiver::default();
        let packed = packet(
            7,
            u32::MAX - 159,
            4,
            &[11, END_BIT, 0, 160, 11, END_BIT, 0, 160],
        );
        assert_eq!(
            receiver.receive(&packed, u16::MAX).collect::<Vec<_>>(),
            ['#', '#']
        );
        let second = packet(7, 0, 5, &[11, END_BIT, 0, 160]);
        assert_eq!(receiver.receive(&second, u16::MAX).next(), None);
    }

    #[test]
    fn ignores_incomplete_invalid_and_unnegotiated_events() {
        let mut receiver = DtmfReceiver::default();
        for invalid in [
            &[12, 0, 0, 160][..],
            &[12, END_BIT, 0, 0],
            &[12, END_BIT, 160],
            &[12, END_BIT, 0, 160, 1],
            &[16, END_BIT, 0, 160],
        ] {
            assert_eq!(
                receiver
                    .receive(&packet(7, 1000, 4, invalid), u16::MAX)
                    .next(),
                None
            );
        }
        let end = packet(7, 1000, 5, &[12, END_BIT | 0x40, 0, 160]);
        assert_eq!(receiver.receive(&end, 1 << 11).next(), None);
        assert_eq!(receiver.receive(&end, 1 << 12).next(), Some('A'));
    }
}
