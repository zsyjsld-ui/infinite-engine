//! Standalone persistence primitives. This crate never opens a game's existing
//! saves implicitly and does not publish changes into a live simulation.
#![forbid(unsafe_code)]
mod codec;
pub mod critical;
mod group_commit;
mod journal;
pub mod replica;
mod service;
pub use codec::{Change, DecodedFrame, FrameKind, JournalMark, Limits, RecordKey,
    StoreError, TRANSACTION_ENVELOPE_BYTES, decode_frame, encode_checkpoint,
    encode_transaction, encoded_change_bytes, encoded_transaction_bytes};
pub use group_commit::{
    GroupCommitCoordinator, LogicalCommitOutcome, LogicalTxId, SharedJournalHub, SharedStoreClient,
    StageError,
};
pub use journal::{CheckpointJob,PreparedCheckpoint,CommitReceipt,CommitTiming,Durability,Journal,JournalError,JournalOptions,JournalStatus,Records,Recovered,WriterLockLease,inspect_writer_lock,recover};
pub use service::{AutoCheckpointPolicy,JournalService,JournalTelemetrySnapshot,ServiceOptions,ServiceError,SubmitError,RejectedCommit,Ticket,Completion,CompletionKind,Shutdown};
#[cfg(feature="fault-injection")]
pub use journal::{FaultHook,IoPoint,IoStage};
