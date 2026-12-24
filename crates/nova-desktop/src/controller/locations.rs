use super::{ask, DownloadLocation, Field, Limit, Ui};
use nova_core::replication::PreservationLocation;
use std::path::{Path, PathBuf};

pub(super) fn edit_storage(
    ui: &dyn Ui,
    current: Option<&PreservationLocation>,
    profile: &Path,
) -> Option<PreservationLocation> {
    let path = current.map(|item| item.path.to_string_lossy().into_owned()).unwrap_or_default();
    let scale = Limit::storage(current.and_then(|item| nova_core::drive_size(&item.path)));
    let limit = scale.show(current.and_then(|item| item.limit));
    ask(
        ui,
        if current.is_some() { "Edit preservation location" } else { "Add preservation location" },
        "Save moves objects as needed. The volunteer storage limit still applies across all folders.",
        &[
            Field::Folder {
                label: "Preservation folder",
                value: &path,
                reset: "Use default",
                default: &profile.to_string_lossy(),
            },
            Field::Limit("Folder limit", &limit, &scale),
        ],
        if current.is_some() { "Apply" } else { "Add" },
        |v| Ok(PreservationLocation { path: folder(&v[0])?, limit: scale.parse(&v[1])? }),
    )
}

fn folder(text: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(text);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err("Choose a folder or enter its full path.".into())
    }
}

pub(super) fn edit(
    ui: &dyn Ui,
    current: Option<&DownloadLocation>,
    system: &Path,
    is_default: bool,
) -> Option<(DownloadLocation, bool)> {
    let path = current.map(|item| item.path.to_string_lossy()).unwrap_or_default();
    let alias = current.map(|item| item.alias.as_str()).unwrap_or_default();
    let system = system.to_string_lossy();
    let mut fields = vec![
        Field::Folder { label: "Download folder", value: &path, reset: "System folder", default: &system },
        Field::Text("Alias (optional)", alias),
    ];
    if !is_default {
        fields.push(Field::Check("Make this the default location", false));
    }
    ask(
        ui,
        if current.is_some() { "Edit location" } else { "Add location" },
        "Choose a folder. An alias replaces its path in the “Download to” menu.",
        &fields,
        if current.is_some() { "Apply" } else { "Add" },
        |v| {
            let location = DownloadLocation { path: folder(&v[0])?, alias: v[1].trim().to_owned() };
            Ok((location, v.get(2).is_some_and(|v| v == "true")))
        },
    )
}
