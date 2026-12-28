//! Vehicle parameters: the fetched list, its descriptions, and writes (spec FLT-28 to FLT-30).

mod fetch;
pub(crate) mod http;
pub mod metadata;
pub mod sections;
pub(crate) mod write;
mod write_http;

pub(crate) use fetch::Current;
pub use fetch::{
    AUTO_RETRY_AFTER, Book, FetchFailure, FetchRefusal, FetchState, NoCurrentList, PROGRESS_EVERY,
    Param, ParamList, Params, VehicleParams,
};
pub(crate) use http::number;
pub use http::{
    ParamFetchFailure, ParamFetchState, ParamFetchView, ParamFirmware, ParamListView,
    ParamMetadataChoice, ParamRow, ParamTypeName, ParamsError, VehicleParamsView,
};
pub use write::{
    Batch, BatchRow, Change, InvalidValue, Landed, MAX_BATCH_ROWS, ParamWrites, Plan, PlanRow,
    RangeCheck, RevertRow, Reverted, RowOutcome, SafetyRow, SafetyWanted, SafetyWrite, WriteError,
    Written,
};
pub use write_http::{
    EscCalibrationBody, EscCalibrationSet, ParamBatchBody, ParamBatchReverted, ParamBatchRow,
    ParamBatchView, ParamChange, ParamPlanRow, ParamRange, ParamRevertRow, ParamRowOutcome,
    ParamWriteBody, ParamWritten,
};
