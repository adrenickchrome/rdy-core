//! The `release` area of the rdy-qa suite: one test binary (`cargo qa --only release`).
//! One `mod` line per test file in this directory; a file without its line never runs
//! (`tlay1_` checks). Keep the list sorted.
mod release_0590_contract;
mod release_0610_contract;
mod release_0630_contract;
mod release_0640_contract;
mod release_0650_contract;
mod release_0660_contract;
mod release_0670_contract;
mod release_0680_contract;
mod release_0700_contract;
mod release_ae3_contract;
mod release_contract;
mod release_dark_figure_formats;
mod release_disclosure_contract;
mod release_hub_forks_contract;
mod release_hub_ports_contract;
mod release_install;
mod release_install_unix;
mod release_keys;
mod release_m5a_contract;
mod release_m5b_contract;
mod release_m5c_contract;
mod release_mcp_http_contract;
mod release_notices;
mod release_notices_unix;
mod release_one;
mod release_package;
mod release_package_unix;
mod release_readme;
mod release_readme_contract;
mod release_reduction_fixture;
mod release_repo_links_contract;
mod release_repo_links_formats;
mod release_sample;
mod release_sync_client_b_contract;
mod release_sync_client_contract;
