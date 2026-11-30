use arinc429_core::protocol::{
    BINARY_FRAME_LEN, BinaryFrame, find_frame_in_stream, frame_types, opcodes,
};

#[test]
fn test_stream_tx_data_frame_layout_and_codec() {
    let channel = 3u8;
    let seq_num = 1234u16;
    let word = 0xE048D013u32;
    let tag = 9999u32;
    let frame = BinaryFrame::new_stream_tx(channel, seq_num, word, tag);

    assert_eq!(frame.frame_type, frame_types::STREAM_TX_DATA);
    assert_eq!(frame.channel, channel);
    assert_eq!(frame.flags, 0x00);
    assert_eq!(frame.seq_num, seq_num);
    assert_eq!(frame.stream_word(), word);
    assert_eq!(frame.payload_1, tag);

    let mut buf = [0u8; BINARY_FRAME_LEN * 2];
    let encoded_len = frame.encode_to_slice(&mut buf[..BINARY_FRAME_LEN]);
    assert_eq!(encoded_len, 16);

    let (decoded, consumed) =
        find_frame_in_stream(&buf[..BINARY_FRAME_LEN]).expect("Should decode cleanly");
    assert_eq!(consumed, 16);
    assert_eq!(decoded.frame_type, frame_types::STREAM_TX_DATA);
    assert_eq!(decoded.channel, channel);
    assert_eq!(decoded.flags, 0x00);
    assert_eq!(decoded.seq_num, seq_num);
    assert_eq!(decoded.stream_word(), word);
    assert_eq!(decoded.payload_1, tag);
}

#[test]
fn test_stream_credit_frame_layout_and_codec() {
    let channel = 5u8;
    let seq_num = 4321u16;
    let available_slots = 96u32;
    let cumulative_handled = 100_000u32;
    let frame =
        BinaryFrame::new_stream_credit(channel, seq_num, available_slots, cumulative_handled);

    assert_eq!(frame.frame_type, frame_types::STREAM_CREDIT);
    assert_eq!(frame.channel, channel);
    assert_eq!(frame.flags, 0x00);
    assert_eq!(frame.seq_num, seq_num);
    assert_eq!(frame.credit_available_slots(), available_slots);
    assert_eq!(frame.credit_cumulative_handled(), cumulative_handled);

    let mut buf = [0u8; BINARY_FRAME_LEN];
    frame.encode_to_slice(&mut buf);

    let (decoded, consumed) = find_frame_in_stream(&buf).expect("Should decode stream credit");
    assert_eq!(consumed, 16);
    assert_eq!(decoded.frame_type, frame_types::STREAM_CREDIT);
    assert_eq!(decoded.channel, channel);
    assert_eq!(decoded.credit_available_slots(), available_slots);
    assert_eq!(decoded.credit_cumulative_handled(), cumulative_handled);
}

#[test]
fn test_abort_tx_cmd_req() {
    let channel = 2u8;
    let seq = 55u16;
    let frame = BinaryFrame::new_cmd_req(channel, opcodes::ABORT_TX, seq, 0, 0);

    assert_eq!(frame.frame_type, frame_types::CMD_REQ);
    assert_eq!(frame.channel, channel);
    assert_eq!(frame.opcode(), opcodes::ABORT_TX);
    assert_eq!(frame.seq_num, seq);

    let mut buf = [0u8; BINARY_FRAME_LEN];
    frame.encode_to_slice(&mut buf);

    let (decoded, consumed) = find_frame_in_stream(&buf).expect("Should decode abort tx cmd");
    assert_eq!(consumed, 16);
    assert_eq!(decoded.opcode(), opcodes::ABORT_TX);
}

#[test]
fn test_stream_frame_crc_corruption_rejection() {
    let frame = BinaryFrame::new_stream_tx(0, 1, 0x12345678, 0);
    let mut buf = [0u8; BINARY_FRAME_LEN];
    frame.encode_to_slice(&mut buf);

    // Corrupt one bit in payload
    buf[7] ^= 0x04;
    assert!(find_frame_in_stream(&buf).is_none());
}

#[test]
fn test_ctrl_channels_and_pass_mask_codec() {
    use arinc429_core::protocol::{ALL_CHANNELS_ID, ack_status, ctrl_actions};

    let run_cmd = BinaryFrame::new_cmd_req(0, opcodes::CTRL_CHANNELS, 7, 0x0005, ctrl_actions::RUN);
    let mut raw = [0u8; BINARY_FRAME_LEN];
    run_cmd.encode(&mut raw);
    let decoded = BinaryFrame::decode(&raw).unwrap();
    assert_eq!(decoded.opcode(), opcodes::CTRL_CHANNELS);
    assert_eq!(decoded.payload_0, 0x0005);
    assert_eq!(decoded.payload_1, ctrl_actions::RUN);

    let reset_all = BinaryFrame::new_cmd_req(ALL_CHANNELS_ID, opcodes::RESET_PASS_MASK, 8, 0, 0);
    reset_all.encode(&mut raw);
    let decoded_reset = BinaryFrame::decode(&raw).unwrap();
    assert_eq!(decoded_reset.channel, ALL_CHANNELS_ID);
    assert_eq!(decoded_reset.opcode(), opcodes::RESET_PASS_MASK);

    let chunk = BinaryFrame::new_cmd_req(3, opcodes::SET_PASS_MASK_2, 9, 0x1122_3344, 0x5566_7788);
    chunk.encode(&mut raw);
    let decoded_chunk = BinaryFrame::decode(&raw).unwrap();
    assert_eq!(decoded_chunk.channel, 3);
    assert_eq!(decoded_chunk.opcode() & 0x03, 2);
    assert_eq!(decoded_chunk.payload_0, 0x1122_3344);
    assert_eq!(decoded_chunk.payload_1, 0x5566_7788);

    // CyclicTx protocol opcodes & ERR_CYCLIC_MODE roundtrip
    for (ch, op, seq, p0, p1) in [
        (0, opcodes::ADD_CYCLIC_TX, 11u16, 20_000u32, 0xE048_D013u32),
        (0, opcodes::UPDATE_CYCLIC_TX, 12, 3, 0x8012_3401),
        (0, opcodes::QUERY_CYCLIC_STATUS, 13, 0, 0),
    ] {
        let req = BinaryFrame::new_cmd_req(ch, op, seq, p0, p1);
        req.encode(&mut raw);
        let dec = BinaryFrame::decode(&raw).unwrap();
        assert_eq!(dec.channel, ch);
        assert_eq!(dec.opcode(), op);
        assert_eq!(dec.seq_num, seq);
        assert_eq!(dec.payload_0, p0);
        assert_eq!(dec.payload_1, p1);
    }

    let ack = BinaryFrame::new_cmd_ack(0, ack_status::ERR_CYCLIC_MODE, 14, 0, 0);
    ack.encode(&mut raw);
    let dec_ack = BinaryFrame::decode(&raw).unwrap();
    assert_eq!(dec_ack.ack_status(), ack_status::ERR_CYCLIC_MODE);
}
