//! Table rows the GCS never answers, each with the spec line that moves it out.

use crate::check::{Disposition, Key, Why};

const fn file(path: &'static str, why: Why) -> Disposition {
    Disposition {
        key: Key::File(path),
        why,
    }
}

const fn situation(id: &'static str, why: Why) -> Disposition {
    Disposition {
        key: Key::Situation(id),
        why,
    }
}

pub const DISPOSITIONS: &[Disposition] = &[
    situation(
        "ai_models_model_inspection_failed",
        Why::RemovedBySpec {
            feature: "DEP-01",
            quote: "검사는 관리자 권한, 크기 상한(기본 4 GiB, 설정으로 바꾼다), sha256 계산뿐이다.",
        },
    ),
    situation(
        "ai_models_delete_import_unknown_model_import",
        Why::RemovedBySpec {
            feature: "DEP-01",
            quote: "비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다.",
        },
    ),
    situation(
        "ai_models_import_in_progress",
        Why::RemovedBySpec {
            feature: "DEP-01",
            quote: "비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다.",
        },
    ),
    situation(
        "ai_models_import_not_draft",
        Why::RemovedBySpec {
            feature: "DEP-01",
            quote: "비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다.",
        },
    ),
    situation(
        "ai_models_invalid_import_settings",
        Why::RemovedBySpec {
            feature: "DEP-01",
            quote: "비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다.",
        },
    ),
    situation(
        "ai_models_job_unknown_model_import",
        Why::RemovedBySpec {
            feature: "DEP-01",
            quote: "비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다.",
        },
    ),
    situation(
        "ai_models_unknown_import",
        Why::RemovedBySpec {
            feature: "DEP-01",
            quote: "비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다.",
        },
    ),
    situation(
        "ai_models_unsupported_precision",
        Why::RemovedBySpec {
            feature: "DEP-01",
            quote: "비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다.",
        },
    ),
    file(
        "backend/api/profile_registry_routes.py",
        Why::Retired("FLT-08"),
    ),
    situation(
        "payload_registry_require_store_storage_disabled",
        Why::Retired("FLT-08"),
    ),
    situation(
        "vehicle_enrollment_storage_disabled",
        Why::Retired("FLT-08"),
    ),
    situation(
        "vehicle_registry_require_store_storage_disabled",
        Why::Retired("FLT-08"),
    ),
    situation("vehicle_teams_storage_disabled", Why::Retired("FLT-08")),
    situation(
        "fleet_survey_assistant_login_assistant_not_local",
        Why::Retired("MIS-17"),
    ),
    file(
        "backend/api/routers/setup_storage.py",
        Why::Retired("PLT-17"),
    ),
    file(
        "backend/platform/storage/docker_exec_backup.py",
        Why::Retired("PLT-17"),
    ),
    situation("ai_deploy_storage_disabled", Why::Retired("PLT-17")),
    situation("ai_fleet_status_storage_disabled", Why::Retired("PLT-17")),
    situation("ai_model_approval_storage_disabled", Why::Retired("PLT-17")),
    situation(
        "ai_model_families_family_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation("ai_models_storage_disabled", Why::Retired("PLT-17")),
    situation(
        "ai_models_upload_model_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation("ai_task_profiles_storage_disabled", Why::Retired("PLT-17")),
    situation(
        "audit_events_list_audit_events_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "data_lineage_get_lineage_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "data_retention_refusal_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "data_retention_update_policies_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "database_backup_produce_backup_tool_missing",
        Why::Retired("PLT-17"),
    ),
    situation(
        "database_backup_require_tool_backup_tool_missing",
        Why::Retired("PLT-17"),
    ),
    situation(
        "database_backups_models_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "database_backups_refusal_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "flight_events_list_flight_events_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "flight_records_delete_sortie_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "flight_records_get_sortie_efficiency_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "flight_records_get_sortie_plan_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "flight_records_get_sortie_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "flight_records_get_sortie_track_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "flight_records_indexed_file_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation("restore_apply_database_in_use", Why::Retired("PLT-17")),
    situation("restore_apply_instance_running", Why::Retired("PLT-17")),
    situation("restore_apply_instance_running_2", Why::Retired("PLT-17")),
    situation(
        "restore_apply_restore_database_missing",
        Why::Retired("PLT-17"),
    ),
    situation(
        "restore_resolve_targets_not_installed",
        Why::Retired("PLT-17"),
    ),
    situation(
        "restore_resolve_targets_superuser_secret_missing",
        Why::Retired("PLT-17"),
    ),
    situation("restore_stage_database_unreachable", Why::Retired("PLT-17")),
    situation(
        "sortie_capture_check_get_sortie_capture_check_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "sortie_capture_check_get_sortie_group_capture_check_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation(
        "sortie_terrain_track_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    situation("vehicle_config_storage_disabled", Why::Retired("PLT-17")),
    situation(
        "vehicle_link_signing_storage_disabled",
        Why::Retired("PLT-17"),
    ),
    file(
        "backend/fleet/adapters/postgres_part_registry_store.py",
        Why::Studio("STU-03"),
    ),
    situation("part_registry_draft_invalid_part", Why::Studio("STU-03")),
    situation("part_registry_part_invalid_part", Why::Studio("STU-03")),
    situation(
        "part_registry_part_part_catalog_read_only",
        Why::Studio("STU-03"),
    ),
    situation("part_registry_part_part_name_taken", Why::Studio("STU-03")),
    situation(
        "part_registry_part_part_no_catalog_match",
        Why::Studio("STU-03"),
    ),
    situation("part_registry_part_part_outdated", Why::Studio("STU-03")),
    situation(
        "part_registry_switch_part_to_catalog_part_no_catalog_match",
        Why::Studio("STU-03"),
    ),
    situation(
        "part_registry_user_part_part_catalog_read_only",
        Why::Studio("STU-03"),
    ),
    file(
        "backend/fleet/adapters/postgres_part_photo_store.py",
        Why::Studio("STU-06"),
    ),
    file(
        "backend/fleet/part_photos/part_photo_images.py",
        Why::Studio("STU-06"),
    ),
    file(
        "backend/fleet/part_photos/part_photo_service.py",
        Why::Studio("STU-06"),
    ),
    situation(
        "part_photos_part_photo_format_unsupported",
        Why::Studio("STU-06"),
    ),
    situation(
        "part_photos_part_photo_invalid_image",
        Why::Studio("STU-06"),
    ),
    situation("part_photos_part_photo_limit", Why::Studio("STU-06")),
    situation("part_photos_part_photo_store_failed", Why::Studio("STU-06")),
    situation("part_photos_part_photo_too_large", Why::Studio("STU-06")),
    situation(
        "part_photos_read_body_part_photo_too_large",
        Why::Studio("STU-06"),
    ),
    situation(
        "part_photos_require_user_part_part_catalog_read_only",
        Why::Studio("STU-06"),
    ),
    situation(
        "vehicle_spec_registry_draft_invalid_vehicle_spec",
        Why::Studio("STU-12"),
    ),
    situation(
        "vehicle_spec_registry_vehicle_spec_invalid_vehicle_spec",
        Why::Studio("STU-12"),
    ),
    situation(
        "vehicle_spec_registry_vehicle_spec_vehicle_spec_name_taken",
        Why::Studio("STU-12"),
    ),
    situation(
        "vehicle_spec_registry_vehicle_spec_vehicle_spec_not_found",
        Why::Studio("STU-12"),
    ),
    situation(
        "vehicle_spec_registry_vehicle_spec_vehicle_spec_outdated",
        Why::Studio("STU-12"),
    ),
    situation(
        "postgres_vehicle_spec_store_add_version_vehicle_spec_outdated",
        Why::Studio("STU-12"),
    ),
    situation(
        "postgres_vehicle_spec_store_write_failure_invalid_vehicle_spec",
        Why::Studio("STU-12"),
    ),
    situation(
        "postgres_vehicle_spec_store_write_failure_vehicle_spec_name_taken",
        Why::Studio("STU-12"),
    ),
    file(
        "backend/fleet/vehicle_spec_composition/composition_resolution.py",
        Why::Studio("STU-13"),
    ),
    file(
        "backend/api/routers/vehicle_spec_composition.py",
        Why::Studio("STU-14"),
    ),
    file(
        "backend/fleet/payload_registry/spec_payload_mount.py",
        Why::Studio("STU-14"),
    ),
    file(
        "backend/api/routers/part_credibility.py",
        Why::Studio("STU-15"),
    ),
    file(
        "backend/fleet/sim_vehicle_model/multicopter_sim_model.py",
        Why::Studio("STU-17"),
    ),
    file("backend/api/routers/vehicle_sim.py", Why::Studio("STU-22")),
    file(
        "backend/fleet/sitl_heightmap_collision_offset.py",
        Why::Studio("STU-22"),
    ),
    file("backend/fleet/sitl_world_library.py", Why::Studio("STU-22")),
    file("backend/fleet/sitl_world_sdf.py", Why::Studio("STU-22")),
    file(
        "backend/fleet/sitl_instance_service.py",
        Why::Studio("STU-29"),
    ),
    situation("errors_sim_already_running", Why::Studio("STU-29")),
    situation("errors_sim_container_start_failed", Why::Studio("STU-29")),
    situation("errors_sim_docker_unavailable", Why::Studio("STU-29")),
    situation("errors_sim_image_missing", Why::Studio("STU-29")),
    situation("errors_sim_invalid_sim_config", Why::Studio("STU-29")),
    situation("errors_sim_port_exhausted", Why::Studio("STU-29")),
    situation("errors_sim_sim_busy", Why::Studio("STU-29")),
    situation("errors_sim_sim_limit_reached", Why::Studio("STU-29")),
    situation("errors_sim_storage_unavailable", Why::Studio("STU-29")),
    situation("errors_sim_unknown_sim_instance", Why::Studio("STU-29")),
    file(
        "backend/fleet/drone_source_commit.py",
        Why::Studio("STU-31"),
    ),
    file(
        "backend/fleet/sim_companion_image_plan.py",
        Why::Studio("STU-31"),
    ),
    file(
        "backend/fleet/sim_companion_pairing.py",
        Why::Studio("STU-31"),
    ),
    situation(
        "app_companion_asset_invalid_sim_config",
        Why::Studio("STU-31"),
    ),
    file(
        "backend/fleet/sim_open_world_geometry.py",
        Why::Studio("STU-32"),
    ),
    file(
        "backend/fleet/sim_open_world_sessions.py",
        Why::Studio("STU-32"),
    ),
    situation("errors_sim_open_world_closing", Why::Studio("STU-32")),
    situation("errors_sim_open_world_not_found", Why::Studio("STU-32")),
    situation("errors_sim_open_world_px4_only", Why::Studio("STU-32")),
    situation("errors_sim_spawn_too_close", Why::Studio("STU-32")),
    situation("errors_sim_spawn_too_far", Why::Studio("STU-32")),
    file("backend/fleet/sim_camera_payload.py", Why::Studio("STU-33")),
    file(
        "backend/fleet/adapters/docker_cli_runtime.py",
        Why::Studio("STU-38"),
    ),
    file(
        "backend/api/routers/sim_flight_check.py",
        Why::Studio("STU-39"),
    ),
    file(
        "backend/fleet/adapters/postgres_flight_check_store.py",
        Why::Studio("STU-39"),
    ),
    file(
        "backend/fleet/sim_flight_check/flight_check_service.py",
        Why::Studio("STU-39"),
    ),
];

/// The old Studio spec router also served FLT-16's `GET/PUT /vehicle-registry/{sysid}/spec-version`,
/// which the GCS answers with `RegistryError`. No disposition may take those rows from it.
#[test]
fn dispositions_leave_flt16_spec_version_rows_to_claims() {
    use crate::check::{Inputs, Problem, check};

    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let problems = check(&Inputs {
        table: &table,
        spec_index: "",
        spec_parts: &[],
        claims: "",
        dispositions: DISPOSITIONS,
    });
    let unclaimed: Vec<&str> = problems
        .iter()
        .filter_map(|problem| match problem {
            Problem::Uncovered { situation_id, .. } => Some(situation_id.as_str()),
            _ => None,
        })
        .collect();
    for id in [
        "vehicle_spec_registry_vehicle_spec_unknown_vehicle",
        "vehicle_spec_registry_vehicle_spec_vehicle_spec_version_not_found",
        "vehicle_spec_registry_vehicle_spec_storage_unavailable",
    ] {
        assert!(
            unclaimed.contains(&id),
            "a disposition covers {id}, which FLT-16's spec-version routes answer"
        );
    }
}
