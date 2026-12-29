# The common Cargo packaging command supplies a stripped release binary.
%global debug_package %{nil}

Name:           ngwriter
Version:        %{ngwriter_version}
Release:        1.%{ngwriter_dist}
Summary:        A tiny, focused note-taking app for Ngwg
License:        LicenseRef-AOSL-1.0
URL:            https://github.com/Ngwgers/Ngwriter
Requires:       git-core
Requires:       coreutils
Requires:       adwaita-icon-theme
Recommends:     xdg-desktop-portal

%description
Capture quick notes, edit Markdown with a live preview, and manage Ngwg
site content in a GTK desktop app. Save drafts locally and publish with Git.

%install
mkdir -p "%{buildroot}"
cp -a "$NGWRITER_STAGE/usr" "%{buildroot}/"

%files
%defattr(-,root,root,-)
%{_bindir}/ngwriter
%{_datadir}/applications/org.ngwriter.Ngwriter.desktop
%license %{_datadir}/licenses/ngwriter
%doc %{_datadir}/doc/ngwriter
