//! Vehicle parameters: the fetched list and its descriptions (spec FLT-28, FLT-29).

mod fetch;
mod http;
pub mod metadata;
pub mod sections;

pub use fetch::{
    AUTO_RETRY_AFTER, Book, FetchFailure, FetchRefusal, FetchState, PROGRESS_EVERY, Param,
    ParamList, Params, VehicleParams,
};
pub use http::{
    ParamFetchFailure, ParamFetchState, ParamFetchView, ParamFirmware, ParamListView,
    ParamMetadataChoice, ParamRow, ParamTypeName, ParamsError, VehicleParamsView,
};
