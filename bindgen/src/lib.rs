/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

pub mod gen_cs;

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use clap::Parser;
pub use gen_cs::generate_bindings;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uniffi_bindgen::{
    BindgenLoader, BindgenPaths, BindgenPathsLayer, CargoMetadataOptions, Component, GlobalConfig,
};

#[derive(Parser)]
#[clap(name = "uniffi-bindgen")]
#[clap(version = clap::crate_version!())]
#[clap(propagate_version = true)]
struct Cli {
    /// Directory in which to write generated files. Default is same folder as .udl file.
    #[clap(long, short)]
    out_dir: Option<Utf8PathBuf>,

    /// Path to the optional uniffi config file. If not provided, uniffi-bindgen will try to guess it from the UDL's file location.
    #[clap(long, short)]
    config: Option<Utf8PathBuf>,

    /// Pass in a cdylib path rather than a UDL file
    #[clap(long = "library", requires = "out-dir")]
    library_mode: bool,

    /// When `--library` is passed, only generate bindings for one crate
    #[clap(long = "crate", requires = "library-mode")]
    crate_name: Option<String>,

    /// Path to the UDL file, or cdylib if `library-mode` is specified
    source: Utf8PathBuf,

    /// Do not try to format the generated bindings.
    #[clap(long, short)]
    no_format: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigRoot {
    #[serde(default)]
    bindings: ConfigBindings,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigBindings {
    #[serde(default)]
    csharp: gen_cs::Config,
}

fn write_bindings(
    out_dir: &Utf8Path,
    components: &[Component<gen_cs::Config>],
    try_format_code: bool,
) -> anyhow::Result<()> {
    for Component { ci, config, .. } in components {
        let bindings_file = out_dir.join(format!("{}.cs", ci.namespace()));
        println!("Writing bindings file {bindings_file}");
        let bindings = gen_cs::formatting::add_header(generate_bindings(config, ci)?);
        fs_err::write(&bindings_file, bindings)?;

        if try_format_code {
            if let Err(error) = gen_cs::formatting::format(&bindings_file) {
                eprintln!("CSharpier could not format {bindings_file}. Run dotnet tool install -g csharpier to install it. {error:#}");
            }
        }
    }
    Ok(())
}

fn update_component_configs(cdylib: Option<&str>, components: &mut [Component<gen_cs::Config>]) {
    for c in &mut *components {
        c.config
            .namespace
            .get_or_insert_with(|| format!("uniffi.{}", c.ci.namespace()));

        c.config.cdylib_name.get_or_insert_with(|| {
            cdylib
                .map(str::to_owned)
                .unwrap_or_else(|| format!("uniffi_{}", c.ci.namespace()))
        });

        if !c.config.rename().is_empty() {
            uniffi_bindgen::interface::rename(&mut c.ci, c.config.rename());
        }
    }
    let packages = HashMap::<String, String>::from_iter(
        components
            .iter()
            .map(|c| (c.ci.crate_name().to_string(), c.config.package_name())),
    );
    for c in &mut *components {
        for (ext_crate, ext_package) in &packages {
            if ext_crate != c.ci.crate_name() && !c.config.external_packages.contains_key(ext_crate)
            {
                c.config
                    .external_packages
                    .insert(ext_crate.to_string(), ext_package.clone());
            }
        }
    }
}

struct UdlCrateRoot(Utf8PathBuf);

impl BindgenPathsLayer for UdlCrateRoot {
    fn get_crate_root(&self, _crate_name: &str) -> Option<Utf8PathBuf> {
        Some(self.0.clone())
    }
}

pub fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut paths = BindgenPaths::default();
    if cli.library_mode {
        paths.add_cargo_metadata_layer(CargoMetadataOptions::default())?;
    } else {
        paths.add_layer(UdlCrateRoot(
            uniffi_bindgen::guess_crate_root(&cli.source)?.to_owned(),
        ));
    }
    let override_config = cli
        .config
        .as_deref()
        .map(|path| {
            let text = fs_err::read_to_string(path)?;
            toml::de::from_str::<toml::Table>(&text)
                .with_context(|| format!("Could not read C# binding configuration from {path}"))
        })
        .transpose()?;

    let loader = BindgenLoader::new(paths, GlobalConfig::default());
    let metadata = loader.load_metadata(&cli.source)?;
    if let Some(crate_name) = &cli.crate_name {
        anyhow::ensure!(
            metadata.contains_key(crate_name),
            "No UniFFI metadata found for crate {crate_name}"
        );
    }
    let cis = loader.load_cis(&cli.source, metadata)?;
    let mut components = loader.load_components(cis, |_, root_toml| {
        let mut config: toml::Table = root_toml.try_into()?;
        if let Some(overrides) = &override_config {
            uniffi_bindgen::merge_toml(&mut config, overrides.clone())?;
        }
        match config
            .get("bindings")
            .and_then(|bindings| bindings.get("csharp"))
        {
            Some(csharp) => Ok(csharp.clone().try_into()?),
            None => Ok(gen_cs::Config::default()),
        }
    })?;
    let cdylib = loader.library_name(&cli.source);
    update_component_configs(cdylib.as_deref(), &mut components);
    for component in &mut components {
        component.ci.derive_ffi_funcs()?;
        // Replace the loader's pre-rename list without cloning it into the new list.
        component.ci.set_all_component_interfaces(Vec::new());
    }
    let interfaces = components
        .iter()
        .map(|component| component.ci.clone())
        .collect::<Vec<_>>();
    for component in &mut components {
        component
            .ci
            .set_all_component_interfaces(interfaces.clone());
    }
    if let Some(crate_name) = cli.crate_name {
        components.retain(|component| component.ci.crate_name() == crate_name);
    }
    let out_dir = cli
        .out_dir
        .as_deref()
        .unwrap_or_else(|| cli.source.parent().unwrap_or_else(|| Utf8Path::new(".")));
    fs_err::create_dir_all(out_dir)?;
    write_bindings(out_dir, &components, !cli.no_format)
}
