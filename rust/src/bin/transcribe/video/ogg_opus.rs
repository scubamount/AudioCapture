//! Read the recorder's Ogg Opus files without an optional Windows media extension.
use ogg::Packet;
use ogg::reading::{BasePacketReader, PageParser};
use opus::{Channels, Decoder};
use std::fs::File;
use std::io::{self, Cursor, Read, Seek};

struct Packets {
    file: File,
    reader: BasePacketReader,
    serial: Option<[u8; 4]>,
}

impl Packets {
    fn next(&mut self) -> io::Result<Packet> {
        let mut bytes = 0;
        loop {
            if let Some(packet) = self.reader.read_packet() {
                return Ok(packet);
            }
            let mut header = [0; 27];
            self.file.read_exact(&mut header)?;
            let serial = header[14..18].try_into().unwrap();
            if !header.starts_with(b"OggS") || self.serial.get_or_insert(serial) != &serial {
                return Err(io::Error::other("Expected one Ogg Opus stream"));
            }
            let (mut parser, count) = PageParser::new(header).map_err(io::Error::other)?;
            let mut lacing = vec![0; count];
            self.file.read_exact(&mut lacing)?;
            let length = parser.parse_segments(lacing);
            bytes += header.len() + count + length;
            if bytes > 1024 * 1024 {
                return Err(io::Error::other("Ogg packet is too large"));
            }
            let mut payload = vec![0; length];
            self.file.read_exact(&mut payload)?;
            let page = parser
                .parse_packet_data(payload)
                .map_err(io::Error::other)?;
            self.reader.push_page(page).map_err(io::Error::other)?;
        }
    }
}

pub(super) struct OpusPcm {
    packets: Packets,
    decoder: Decoder,
    skip: u64,
    decoded: u64,
    pending: Cursor<Vec<u8>>,
    ended: bool,
}

impl OpusPcm {
    pub(super) fn open(file: File) -> io::Result<Self> {
        let mut packets = Packets {
            file,
            reader: BasePacketReader::new(),
            serial: None,
        };
        let header = packets.next()?;
        let h = &header.data;
        if !header.first_in_stream()
            || !h.starts_with(b"OpusHead")
            || h.len() < 19
            || h[8] != 1
            || !matches!(h[9], 1 | 2)
            || h[18] != 0
        {
            return Err(io::Error::other(
                "Choose a mono or stereo Ogg Opus recording",
            ));
        }
        if !packets.next()?.data.starts_with(b"OpusTags") {
            return Err(io::Error::other("Missing Opus tags"));
        }
        let mut decoder = Decoder::new(16_000, Channels::Mono).map_err(io::Error::other)?;
        decoder
            .set_gain(i16::from_le_bytes([h[16], h[17]]).into())
            .map_err(io::Error::other)?;
        Ok(Self {
            packets,
            decoder,
            skip: u64::from(u16::from_le_bytes([h[10], h[11]])).div_ceil(3),
            decoded: 0,
            pending: Cursor::default(),
            ended: false,
        })
    }

    fn decode_packet(&mut self) -> io::Result<()> {
        let packet = self.packets.next()?;
        if packet.data.is_empty() {
            return Err(io::Error::other("Empty Opus packet"));
        }
        // At 16 kHz an Opus packet contains at most 120 ms of mono PCM.
        let mut pcm = [0i16; 1920];
        let n = self
            .decoder
            .decode(&packet.data, &mut pcm, false)
            .map_err(io::Error::other)?;
        let start = self.decoded;
        self.decoded += n as u64;
        self.ended = packet.last_in_stream();
        if self.ended && self.packets.file.stream_position()? != self.packets.file.metadata()?.len()
        {
            return Err(io::Error::other("Chained Ogg streams are not supported"));
        }
        // Ogg granules count 48 kHz frames, including the encoder delay. Do not
        // transcribe pre-skip or end padding, even if it spans several packets.
        let first = self.skip.saturating_sub(start).min(n as u64) as usize;
        let last = packet
            .absgp_page()
            .div_ceil(3)
            .saturating_sub(start)
            .min(n as u64) as usize;
        self.pending.set_position(0);
        let bytes = self.pending.get_mut();
        bytes.clear();
        bytes.extend(
            pcm[first.min(last)..last]
                .iter()
                .flat_map(|v| v.to_le_bytes()),
        );
        Ok(())
    }
}

impl Read for OpusPcm {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.pending.read(output)?;
            if n != 0 || self.ended || output.is_empty() {
                return Ok(n);
            }
            self.decode_packet()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_capture::encode::Writer;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn reads_finished_recorder_output_and_trims_codec_padding() {
        let path = std::env::temp_dir().join(format!(
            "ac-opus-{}-{}.opus",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let frames = 53_619;
        let mut writer = Writer::open(&path, "opus", 48_000, 1, 32, 0).unwrap();
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| [0.2 * (i as f32 * 0.07).sin(); 2])
            .collect();
        writer.write(&samples).unwrap();
        writer.finish().unwrap();
        let mut pcm = Vec::new();
        OpusPcm::open(File::open(&path).unwrap())
            .unwrap()
            .read_to_end(&mut pcm)
            .unwrap();
        assert_eq!(pcm.len(), frames / 3 * 2);
        assert!(pcm.iter().any(|b| *b != 0));
        let mut contents = fs::read(&path).unwrap();
        contents.pop();
        fs::write(&path, contents).unwrap();
        assert!(
            OpusPcm::open(File::open(&path).unwrap())
                .unwrap()
                .read_to_end(&mut Vec::new())
                .is_err()
        );
        fs::remove_file(path).unwrap();
    }
}
