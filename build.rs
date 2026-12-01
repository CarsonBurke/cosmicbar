/// Exactly the functions `cosmicbar-calendar` calls. The worker loads
/// Evolution Data Server at run time and every one of these must resolve when
/// it does, so a wider list would refuse an older or newer EDS over a function
/// nothing uses.
const FUNCTIONS: &[&str] = &[
    "e_cal_client_connect_sync",
    "e_cal_client_generate_instances_sync",
    "e_cal_client_get_object_list_sync",
    "e_cal_client_get_view_sync",
    "e_cal_client_set_default_timezone",
    "e_cal_client_view_set_fields_of_interest",
    "e_cal_client_view_set_flags",
    "e_cal_client_view_start",
    "e_cal_client_view_stop",
    "e_source_get_display_name",
    "e_source_get_extension",
    "e_source_get_uid",
    "e_source_registry_check_enabled",
    "e_source_registry_list_sources",
    "e_source_registry_new_sync",
    "e_source_selectable_get_color",
    "e_source_selectable_get_selected",
    "g_bus_get_sync",
    "g_bus_watch_name_on_connection",
    "g_error_free",
    "g_list_free",
    "g_main_context_iteration",
    "g_main_context_wakeup",
    "g_object_unref",
    "g_signal_connect_data",
    "g_slist_free_full",
    "i_cal_component_get_dtstart",
    "i_cal_component_get_location",
    "i_cal_component_get_status",
    "i_cal_component_get_summary",
    "i_cal_component_get_uid",
    "i_cal_time_as_timet_with_zone",
    "i_cal_time_get_day",
    "i_cal_time_get_month",
    "i_cal_time_get_timezone",
    "i_cal_time_get_year",
    "i_cal_time_is_date",
    "i_cal_timezone_get_builtin_timezone",
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut includes = Vec::new();
    for library in ["libecal-2.0", "libedataserver-1.2"] {
        // Headers only: nothing is linked, so a binary built against one
        // distribution's EDS runs against another's.
        let library = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe(library)
            .expect("install Evolution Data Server development libraries");
        includes.extend(library.include_paths);
    }
    let bindings = FUNCTIONS
        .iter()
        .fold(bindgen::Builder::default(), |builder, function| {
            builder.allowlist_function(function)
        })
        .header_contents(
            "calendar.h",
            "#include <libecal/libecal.h>\n#include <libedataserver/libedataserver.h>\n",
        )
        .clang_args(includes.iter().map(|path| format!("-I{}", path.display())))
        .allowlist_var("E_CAL_CLIENT_SOURCE_TYPE_EVENTS|I_CAL_STATUS_CANCELLED")
        .dynamic_library_name("Eds")
        .dynamic_link_require_all(true)
        .derive_debug(false)
        .layout_tests(false)
        .generate()
        .expect("generate calendar bindings");
    bindings
        .write_to_file(
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("calendar.rs"),
        )
        .unwrap();
}
