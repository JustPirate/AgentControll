%global debug_package %{nil}

Name:           agentcontroll
Version:        %{?pkg_version}%{!?pkg_version:1.1.0}
Release:        1%{?dist}
Summary:        Local-first control plane for coding agents

License:        MIT
URL:            https://github.com/JustPirate/AgentControll
Source0:        %{url}/archive/refs/tags/v%{version}.tar.gz

Recommends:     bubblewrap

%description
AgentControll is a local-first supervisor daemon, PTY terminal multiplexer,
Web Companion, and control plane for AI coding agents including Antigravity,
Claude Code, Codex, and Devin CLI.

%prep
%if %{defined prebuilt_bindir}
%setup -T -c -n %{name}-%{version}
%if %{defined source_root}
cp -a "%{source_root}/LICENSE" .
cp -a "%{source_root}/README.md" .
%else
if [ -f "%{_sourcedir}/LICENSE" ]; then cp -a "%{_sourcedir}/LICENSE" .; fi
if [ -f "%{_sourcedir}/README.md" ]; then cp -a "%{_sourcedir}/README.md" .; fi
%endif
%else
%setup -q -n AgentControll-%{version}
%endif

%build
%if %{undefined prebuilt_bindir}
export CARGO_INCREMENTAL=0
cargo build --release --locked --workspace
%endif

%install
rm -rf %{buildroot}
install -d %{buildroot}%{_bindir}

%if %{defined prebuilt_bindir}
BIN_DIR="%{prebuilt_bindir}"
%else
BIN_DIR="target/release"
%endif

install -m 0755 "${BIN_DIR}/agentcontroll" %{buildroot}%{_bindir}/agentcontroll
install -m 0755 "${BIN_DIR}/agent-control" %{buildroot}%{_bindir}/agent-control
install -m 0755 "${BIN_DIR}/ac" %{buildroot}%{_bindir}/ac
install -m 0755 "${BIN_DIR}/agentcontrold" %{buildroot}%{_bindir}/agentcontrold

%files
%license LICENSE
%doc README.md
%{_bindir}/agentcontroll
%{_bindir}/agent-control
%{_bindir}/ac
%{_bindir}/agentcontrold

%changelog
* Tue Dec 15 2026 AgentControll contributors <https://github.com/JustPirate/AgentControll> - 1.1.0-1
- Release 1.1.0 with presets, Claude isolation, sandboxing, notifications, Web Companion, and native Windows support

* Sat Dec 12 2026 AgentControll contributors <https://github.com/JustPirate/AgentControll> - 1.0.13-1
- Initial RPM package specification for AgentControll
