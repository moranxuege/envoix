use super::*;
use crate::manifest_v2::{
    CompressionPolicyV2, EntryContentDigestV2, ManifestEntryKindV2, ManifestEntryV2,
    ManifestRootV2, ManifestTotalsV2, ManifestV2, SourceCompletenessV2, build_manifest_offer_v2,
};

fn offer() -> ManifestOfferV2 {
    build_manifest_offer_v2(ManifestV2 {
        job_id: JobIdV2([0x11; 16]),
        generation: 3,
        selection_revision: 7,
        compression_policy: CompressionPolicyV2::Smart,
        roots: vec![ManifestRootV2 {
            root_id: 0,
            root_entry_id: 0,
            requested_name: "Photos".into(),
            completeness: SourceCompletenessV2::Complete,
        }],
        entries: vec![
            ManifestEntryV2 {
                entry_id: 0,
                root_id: 0,
                parent_entry_id: None,
                component: "Photos".into(),
                kind: ManifestEntryKindV2::Directory,
                plaintext_size: 0,
                content_digest: EntryContentDigestV2::Deferred,
            },
            ManifestEntryV2 {
                entry_id: 1,
                root_id: 0,
                parent_entry_id: Some(0),
                component: "image.jpg".into(),
                kind: ManifestEntryKindV2::RegularFile,
                plaintext_size: 3,
                content_digest: EntryContentDigestV2::Known(ContentDigestV2([0x22; 32])),
            },
        ],
        totals: ManifestTotalsV2 {
            file_count: 1,
            directory_count: 1,
            total_plaintext_bytes: 3,
        },
    })
    .unwrap()
}

fn identity() -> JobGenerationV2 {
    JobGenerationV2 {
        job_id: JobIdV2([0x11; 16]),
        generation: 3,
    }
}

fn entry_result(entry_id: u32) -> EntryResultV2 {
    EntryResultV2 {
        identity: identity(),
        entry_id,
        result: EntryResultKindV2::Saved,
        final_size: if entry_id == 0 { 0 } else { 3 },
        final_digest: (entry_id == 1).then_some(ContentDigestV2([0x22; 32])),
        final_component_override: None,
    }
}

fn frames() -> Vec<ManifestV2Frame> {
    let offer = offer();
    let accept = ManifestAcceptV2 {
        identity: identity(),
        manifest_digest: offer.structural_digest,
        accept_nonce: [0x33; 32],
        proof_capability: ProofCapabilityV2([0x44; 32]),
        plan_revision: 1,
        root_plans: vec![RootPlanV2 {
            root_id: 0,
            planned_name: "Photos (1)".into(),
        }],
        entry_plans: vec![
            EntryPlanV2 {
                entry_id: 0,
                disposition: EntryDispositionV2::ReceivePayload,
                next_plaintext_block: 0,
            },
            EntryPlanV2 {
                entry_id: 1,
                disposition: EntryDispositionV2::ReceivePayload,
                next_plaintext_block: 0,
            },
        ],
    };
    let accept_body_digest =
        canonical_manifest_v2_frame_body_digest(&ManifestV2Frame::Accept(accept.clone())).unwrap();
    vec![
        ManifestV2Frame::Offer(offer.clone()),
        ManifestV2Frame::Accept(accept),
        ManifestV2Frame::EntryStart(EntryStartV2 {
            identity: identity(),
            entry_id: 1,
            encoding: EntryEncodingV2::Identity,
            plaintext_block_bytes: 4,
        }),
        ManifestV2Frame::EntryContentDigest(EntryContentDigestFrameV2 {
            identity: identity(),
            entry_id: 1,
            digest: ContentDigestV2([0x22; 32]),
            decision: EntryDigestDecisionV2::ContinuePayload,
        }),
        ManifestV2Frame::EntryBlock(EntryBlockV2 {
            identity: identity(),
            entry_id: 1,
            block_index: 0,
            plaintext_offset: 0,
            plaintext_length: 3,
            encoded_bytes: vec![1, 2, 3],
        }),
        ManifestV2Frame::EntryComplete(EntryCompleteV2 {
            identity: identity(),
            entry_id: 1,
            final_size: 3,
            final_digest: ContentDigestV2([0x22; 32]),
            completion_choice: EntryCompletionChoiceV2::PayloadComplete,
        }),
        ManifestV2Frame::EntryResult(entry_result(1)),
        ManifestV2Frame::JobComplete(JobCompleteV2 {
            identity: identity(),
            sender_completion_set_digest: ContentDigestV2([0x55; 32]),
        }),
        ManifestV2Frame::DeliveryProof(DeliveryProofV2 {
            identity: identity(),
            manifest_digest: offer.structural_digest,
            result_set_digest: ContentDigestV2([0x66; 32]),
            proof_nonce: [0x77; 32],
            proof_mac: [0x88; 32],
        }),
        ManifestV2Frame::ResumeRequest(ResumeRequestV2 {
            identity: identity(),
            offer,
            accept_body_digest,
            sender_checkpoint_digest: ContentDigestV2([0x99; 32]),
            challenge_nonce: [0xaa; 32],
        }),
        ManifestV2Frame::ResumeStatus(ResumeStatusV2 {
            identity: identity(),
            accept_body_digest,
            plan_revision: 1,
            entries: vec![
                ResumeEntryV2 {
                    entry_id: 0,
                    arbiter: EntryArbiterV2::PayloadCompleteChosen,
                    next_plaintext_block: 0,
                    content_digest: None,
                    entry_result: Some(entry_result(0)),
                },
                ResumeEntryV2 {
                    entry_id: 1,
                    arbiter: EntryArbiterV2::PayloadOpen,
                    next_plaintext_block: 1,
                    content_digest: Some(ContentDigestV2([0x22; 32])),
                    entry_result: None,
                },
            ],
            challenge_nonce: [0xaa; 32],
            challenge_mac: [0xbb; 32],
        }),
        ManifestV2Frame::Cancel(CancelV2 {
            identity: identity(),
            scope: CancelScopeV2::Entry,
            entry_id: Some(1),
            failure_code: 42,
        }),
        ManifestV2Frame::Error(ManifestErrorV2 {
            identity: identity(),
            failure_code: 43,
            phase: ManifestFailurePhaseV2::Save,
            entry_id: Some(1),
        }),
    ]
}

#[test]
fn every_frozen_frame_round_trips_canonically() {
    for frame in frames() {
        let encoded = encode_manifest_v2_frame(&frame).unwrap();
        assert_eq!(decode_manifest_v2_frame(&encoded).unwrap(), frame);
        assert_eq!(
            canonical_manifest_v2_frame_body_digest(&frame).unwrap(),
            ContentDigestV2(*blake3::hash(&encoded[HEADER_BYTES..]).as_bytes())
        );
    }
}

#[tokio::test]
async fn framed_io_reads_exactly_one_frame() {
    let expected = frames()[4].clone();
    let (mut writer, mut reader) = tokio::io::duplex(1024);
    write_manifest_v2_frame(&mut writer, &expected)
        .await
        .unwrap();
    assert_eq!(read_manifest_v2_frame(&mut reader).await.unwrap(), expected);
}

#[tokio::test]
async fn large_block_io_uses_the_callers_payload_buffers() {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::ReadBuf;

    #[derive(Default)]
    struct FrameIo {
        wire: Vec<u8>,
        offset: usize,
        last_write: usize,
        last_read: usize,
    }

    impl AsyncWrite for FrameIo {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.last_write = bytes.as_ptr() as usize;
            self.wire.extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    impl AsyncRead for FrameIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            self.last_read = buf.initialize_unfilled().as_ptr() as usize;
            let count = (self.wire.len() - self.offset).min(buf.remaining());
            buf.put_slice(&self.wire[self.offset..self.offset + count]);
            self.offset += count;
            Poll::Ready(Ok(()))
        }
    }

    let block = EntryBlockV2 {
        identity: identity(),
        entry_id: 1,
        block_index: 1,
        plaintext_offset: u64::from(crate::manifest_v2::DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES),
        plaintext_length: crate::manifest_v2::DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES,
        encoded_bytes: vec![
            0x55;
            crate::manifest_v2::DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize
        ],
    };
    let mut stream = FrameIo::default();
    let original = block.encoded_bytes.as_ptr() as usize;
    let frame = ManifestV2Frame::EntryBlock(block);
    write_manifest_v2_frame(&mut stream, &frame).await.unwrap();
    assert!(stream.wire == encode_manifest_v2_frame(&frame).unwrap());
    let decoded = read_manifest_v2_frame(&mut stream).await.unwrap();
    assert_eq!(decoded, frame);
    let ManifestV2Frame::EntryBlock(received) = decoded else {
        unreachable!()
    };
    assert_eq!(stream.last_read, received.encoded_bytes.as_ptr() as usize);
    assert_eq!(stream.last_write, original);

    let mut block = received;
    block.plaintext_length = 0;
    let mut wire = Vec::new();
    assert!(matches!(
        write_manifest_v2_frame(&mut wire, &ManifestV2Frame::EntryBlock(block)).await,
        Err(ManifestV2FrameCodecError::InvalidBlock)
    ));
    assert!(wire.is_empty());
}

#[tokio::test]
async fn fragmented_stream_keeps_inline_and_borrowed_block_boundaries() {
    let completion = &frames()[5];
    for length in [INLINE_BLOCK_BYTES, INLINE_BLOCK_BYTES + 1] {
        let block = ManifestV2Frame::EntryBlock(EntryBlockV2 {
            identity: identity(),
            entry_id: 1,
            block_index: 0,
            plaintext_offset: 0,
            plaintext_length: length as u32,
            encoded_bytes: vec![0x5a; length],
        });
        // Even the frame header needs multiple reads.
        let (mut writer, mut reader) = tokio::io::duplex(HEADER_BYTES - 1);
        let send = async {
            write_manifest_v2_frame(&mut writer, &block).await.unwrap();
            write_manifest_v2_frame(&mut writer, completion)
                .await
                .unwrap();
            writer.shutdown().await.unwrap();
        };
        let receive = async {
            assert_eq!(read_manifest_v2_frame(&mut reader).await.unwrap(), block);
            assert_eq!(
                &read_manifest_v2_frame(&mut reader).await.unwrap(),
                completion
            );
        };
        tokio::join!(send, receive);
    }
}

#[tokio::test]
async fn streamed_blocks_match_the_canonical_codec_and_stop_at_the_frame_boundary() {
    let next = encode_manifest_v2_frame(&frames()[5]).unwrap();
    for frame in frames() {
        let mut wire = Vec::new();
        write_manifest_v2_frame(&mut wire, &frame).await.unwrap();
        assert_eq!(wire, encode_manifest_v2_frame(&frame).unwrap());
        wire.extend_from_slice(&next);
        let mut bytes = wire.as_slice();
        assert_eq!(read_manifest_v2_frame(&mut bytes).await.unwrap(), frame);
        assert_eq!(bytes, next);
    }

    let end = HEADER_BYTES + ENTRY_BLOCK_FIXED_PAYLOAD_BYTES;
    for length in [0, 2, 4, MAX_MANIFEST_V2_BLOCK_ENCODED_BYTES + 1] {
        let mut wire = encode_manifest_v2_frame(&frames()[4]).unwrap();
        wire[end - size_of::<u32>()..end].copy_from_slice(&length.to_be_bytes());
        let expected = decode_manifest_v2_frame(&wire).unwrap_err();
        wire.extend_from_slice(&next);
        let mut bytes = wire.as_slice();
        let actual = read_manifest_v2_frame(&mut bytes).await.unwrap_err();
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(bytes, next);
    }
}

#[tokio::test]
async fn stale_offer_digests_never_reach_the_stream_on_send_or_resume() {
    for mut frame in frames() {
        let offer = match &mut frame {
            ManifestV2Frame::Offer(offer) => offer,
            ManifestV2Frame::ResumeRequest(request) => &mut request.offer,
            _ => continue,
        };
        offer.structural_digest.0[0] ^= 1;
        let mut wire = Vec::new();
        assert!(matches!(
            write_manifest_v2_frame(&mut wire, &frame).await,
            Err(ManifestV2FrameCodecError::Offer(_))
        ));
        assert!(wire.is_empty());
    }
}

#[test]
fn malformed_headers_and_noncanonical_fields_are_rejected() {
    let mut encoded = encode_manifest_v2_frame(&frames()[2]).unwrap();
    encoded[6..8].copy_from_slice(&99_u16.to_be_bytes());
    assert!(matches!(
        decode_manifest_v2_frame(&encoded),
        Err(ManifestV2FrameCodecError::UnknownFrameType(99))
    ));

    let invalid_cancel = ManifestV2Frame::Cancel(CancelV2 {
        identity: identity(),
        scope: CancelScopeV2::Job,
        entry_id: Some(1),
        failure_code: 1,
    });
    assert!(matches!(
        encode_manifest_v2_frame(&invalid_cancel),
        Err(ManifestV2FrameCodecError::InvalidCancelScope)
    ));

    let invalid_block = ManifestV2Frame::EntryBlock(EntryBlockV2 {
        identity: identity(),
        entry_id: 1,
        block_index: 0,
        plaintext_offset: 0,
        plaintext_length: 0,
        encoded_bytes: vec![1],
    });
    assert!(matches!(
        encode_manifest_v2_frame(&invalid_block),
        Err(ManifestV2FrameCodecError::InvalidBlock)
    ));
}

#[test]
fn debug_output_redacts_receiver_capability() {
    let accept = match &frames()[1] {
        ManifestV2Frame::Accept(accept) => accept.clone(),
        _ => unreachable!(),
    };
    let debug = format!("{accept:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains(&"44".repeat(32)));
}

#[test]
fn single_buffer_matches_v2_header_and_payload_layout() {
    for frame in frames() {
        if matches!(frame, ManifestV2Frame::Offer(_)) {
            continue;
        }
        let mut payload = Vec::new();
        let kind = encode_payload_prefix(&frame, &mut payload).unwrap();
        if let ManifestV2Frame::EntryBlock(block) = &frame {
            payload.extend_from_slice(&block.encoded_bytes);
        }
        let mut expected = MAGIC.to_vec();
        expected.extend_from_slice(&MANIFEST_V2_PROTOCOL_VERSION.to_be_bytes());
        expected.extend_from_slice(&(kind as u16).to_be_bytes());
        expected.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        expected.extend_from_slice(&payload);
        assert_eq!(encode_manifest_v2_frame(&frame).unwrap(), expected);
    }
}

fn repair_status() -> ResumeStatusV2 {
    frames()
        .into_iter()
        .find_map(|frame| match frame {
            ManifestV2Frame::ResumeStatus(status) => Some(status),
            _ => None,
        })
        .unwrap()
}

#[test]
fn repair_status_extends_only_the_negotiated_frame_and_numbers_bits_from_the_hole() {
    let status = repair_status();
    let base = encode_manifest_v2_frame(&ManifestV2Frame::ResumeStatus(status.clone())).unwrap();
    let map = RepairBitmapV2 {
        entry_id: 1,
        first_block: 1,
        verified: vec![0b1000_0010, 0b101],
    };
    for block in 0..20 {
        assert_eq!(map.contains(block), [2, 8, 9, 11].contains(&block));
    }
    assert_eq!(map.last_verified(), Some(11));
    let frame = ManifestV2Frame::ResumeRepair {
        status,
        bitmaps: vec![map],
    };
    let wire = encode_manifest_v2_frame(&frame).unwrap();
    assert_eq!(wire[6..8], 14_u16.to_be_bytes());
    assert_eq!(wire[HEADER_BYTES..base.len()], base[HEADER_BYTES..]);
    assert_eq!(
        wire[base.len()..],
        [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 2, 0x82, 5]
    );
    assert_eq!(decode_manifest_v2_frame(&wire).unwrap(), frame);
    let mut invalid = wire.clone();
    invalid[6..8].copy_from_slice(&11_u16.to_be_bytes());
    assert!(matches!(
        decode_manifest_v2_frame(&invalid),
        Err(ManifestV2FrameCodecError::TrailingBytes)
    ));
    for (index, value) in [
        (base.len() + 3, 3),
        (base.len() + 7, 0),
        (base.len() + 7, 2),
        (base.len() + 8, 1),
        (base.len() + 12, 1),
        (base.len() + 13, 0),
    ] {
        let mut invalid = wire.clone();
        invalid[index] = value;
        assert!(
            decode_manifest_v2_frame(&invalid).is_err(),
            "accepted change at {index}"
        );
    }
}

#[test]
fn repair_bitmaps_reject_noncanonical_boundaries_order_and_excessive_sizes() {
    let mut status = repair_status();
    let map = RepairBitmapV2 {
        entry_id: 1,
        first_block: 1,
        verified: vec![2],
    };
    assert!(status.validate_bitmaps(&[]).is_err());
    for verified in [
        vec![],
        vec![0],
        vec![1],
        vec![2, 0],
        vec![2; MAX_REPAIR_BITMAP_BYTES + 1],
    ] {
        assert!(
            status
                .validate_bitmaps(&[RepairBitmapV2 { verified, ..map }])
                .is_err()
        );
    }
    assert!(
        status
            .validate_bitmaps(&[map.clone(), map.clone()])
            .is_err()
    );
    assert!(
        status
            .validate_bitmaps(&[RepairBitmapV2 {
                first_block: 0,
                ..map.clone()
            }])
            .is_err()
    );
    status.entries[0].entry_result = None;
    status.entries[0].arbiter = EntryArbiterV2::PayloadOpen;
    let other = RepairBitmapV2 {
        entry_id: 0,
        first_block: 0,
        verified: vec![2],
    };
    assert!(
        status
            .validate_bitmaps(&[other.clone(), map.clone()])
            .is_ok()
    );
    assert!(
        status
            .validate_bitmaps(&[map.clone(), other.clone()])
            .is_err()
    );
    assert!(
        status
            .validate_bitmaps(&[
                other,
                RepairBitmapV2 {
                    verified: vec![2; MAX_REPAIR_BITMAP_BYTES],
                    ..map.clone()
                }
            ])
            .is_err()
    );
    status.entries[1].next_plaintext_block = u64::MAX;
    assert!(
        status
            .validate_bitmaps(&[RepairBitmapV2 {
                first_block: u64::MAX,
                ..map
            }])
            .is_err()
    );
}

#[test]
fn destination_errors_are_bound_to_the_job_and_do_not_carry_diagnostics() {
    for (code, cause) in [
        (0x1001, TransferCause::ReceiverSpaceInsufficient),
        (0x1002, TransferCause::ReceiverDestinationDecisionRequired),
    ] {
        let error = ManifestErrorV2::destination_rejection(identity(), cause).unwrap();
        assert_eq!(error.failure_code, code);
        let encoded = encode_manifest_v2_frame(&ManifestV2Frame::Error(error)).unwrap();
        assert_eq!(
            encoded.len(),
            HEADER_BYTES + COMMON_PREFIX_BYTES + 4 + 1 + 1
        );
        assert_eq!(error.destination_cause(identity()), Some(cause));
        assert_eq!(
            error.destination_cause(JobGenerationV2 {
                generation: 99,
                ..identity()
            }),
            None
        );
        for invalid in [
            ManifestErrorV2 {
                entry_id: Some(0),
                ..error
            },
            ManifestErrorV2 {
                failure_code: u32::MAX,
                ..error
            },
            ManifestErrorV2 {
                phase: ManifestFailurePhaseV2::Payload,
                ..error
            },
        ] {
            assert!(invalid.destination_cause(identity()).is_none());
        }
    }
    assert!(
        ManifestErrorV2::destination_rejection(
            identity(),
            TransferCause::ProtocolOrIntegrityFailure
        )
        .is_none()
    );
}
