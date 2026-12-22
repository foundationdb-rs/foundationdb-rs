//! Simulation workloads that verify the `foundationdb` crates.
//!
//! Every workload runs inside FoundationDB's deterministic simulator, under
//! network partitions, process failures, recoveries and buggify. They all live
//! in this one shared object (`libfoundationdb_sims.so`): a library can only
//! export one workload factory, so [`SimsFactory`] picks the workload named by
//! the `workloadName` of the test file. The test files are in `test_files/`.
//!
//! * `CursorWorkload` ([`cursor`]): the resumable cursors of
//!   `foundationdb::cursor` against a reference model.
//! * `LeaderElectionWorkload` ([`leader_election`]): the poll-based
//!   `LeaderElection` recipe composed with `RankedRegister` fencing, against a
//!   commit-order oracle.

mod cursor;
mod leader_election;

use foundationdb_simulation::{
    RustWorkload, RustWorkloadFactory, SingleRustWorkload, WorkloadContext, WrappedWorkload,
    register_factory,
};

pub use cursor::CursorWorkload;
pub use leader_election::LeaderElectionWorkload;

/// Creates the workload named by the `workloadName` of the test file.
pub struct SimsFactory;

impl RustWorkloadFactory for SimsFactory {
    fn create(name: String, context: WorkloadContext) -> WrappedWorkload {
        match name.as_str() {
            "CursorWorkload" => CursorWorkload::new(name, context).wrap(),
            "LeaderElectionWorkload" => LeaderElectionWorkload::new(name, context).wrap(),
            _ => panic!(
                "unknown workload {name:?}: foundationdb-sims provides CursorWorkload and \
                 LeaderElectionWorkload"
            ),
        }
    }
}

register_factory!(SimsFactory);
