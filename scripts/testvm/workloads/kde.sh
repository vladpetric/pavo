# shellcheck shell=bash disable=SC2086 # $TRIPLE
# Plasma and all that it needs, in the order they build; for build.sh.

kde_environment() {
    # C libraries and headers in $P are there for the compiler as a
    # distribution's would be, before the ones of this one.
    export C_INCLUDE_PATH=$P/include CPLUS_INCLUDE_PATH=$P/include LIBRARY_PATH=$P/lib
    export PKG_CONFIG=$T/bin/pkgconf PKG_CONFIG_LIBDIR=$P/lib/pkgconfig:$P/share/pkgconfig
    export PATH=$PATH:$P/bin:$P/sbin PYTHONDONTWRITEBYTECODE=1
    export XDG_DATA_DIRS=$P/share:/usr/share
    # what Qt programs that run in the build look for
    export QT_QPA_PLATFORM=offscreen
    cmake_args=(-G Ninja -DCMAKE_INSTALL_PREFIX="$P" -DCMAKE_INSTALL_LIBDIR=lib
        -DCMAKE_BUILD_TYPE=Release -DCMAKE_C_FLAGS_RELEASE="-O2 -DNDEBUG" -DCMAKE_CXX_FLAGS_RELEASE="-O2 -DNDEBUG"
        -DCMAKE_C_FLAGS= -DCMAKE_CXX_FLAGS=
        # nothing from the distribution but programs
        -DCMAKE_PREFIX_PATH="$P" -DCMAKE_FIND_ROOT_PATH="$P" -DCMAKE_FIND_ROOT_PATH_MODE_PROGRAM=NEVER
        -DCMAKE_FIND_ROOT_PATH_MODE_LIBRARY=ONLY -DCMAKE_FIND_ROOT_PATH_MODE_INCLUDE=ONLY
        -DCMAKE_FIND_ROOT_PATH_MODE_PACKAGE=ONLY -DCMAKE_POLICY_VERSION_MINIMUM=3.5
        # a cache can't do much with precompiled headers
        -DCMAKE_DISABLE_PRECOMPILE_HEADERS=ON
        -DBUILD_SHARED_LIBS=ON -DBUILD_TESTING=OFF -Wno-dev)
    qt_args=(-DQT_BUILD_TESTS=OFF -DQT_BUILD_EXAMPLES=OFF -DBUILD_WITH_PCH=OFF -DQT_GENERATE_SBOM=OFF)
    kf_args=(-DKDE_INSTALL_USE_QT_SYS_PATHS=ON -DBUILD_PYTHON_BINDINGS=OFF -DBUILD_DESIGNERPLUGIN=OFF
        -DBUILD_QCH=OFF -DBUILD_DOC=OFF -DBUILD_DOCS=OFF -DBUILD_EXAMPLES=OFF -DENABLE_PCH=OFF -DBUILD_QT5=OFF -DQT_MAJOR_VERSION=6 -DFLEX_INCLUDE_DIR=/usr/include
        -DXATTR_INCLUDE=/usr/include)
}

# One per build system: they are run in an empty build directory.
cmake_() { # DIR ARGS...
    local d=$S/$1; shift
    "$T/bin/cmake" "$d" "${cmake_args[@]}" "$@"
    ninja
    ninja install
}
meson_() {
    local d=$S/$1; shift
    # disabled is what isn't asked for, not what isn't there
    "$T/bin/meson" setup . "$d" --prefix="$P" --libdir=lib --buildtype=plain -Db_ndebug=true \
        --auto-features=disabled --wrap-mode=nodownload "$@"
    ninja
    ninja install
}
autotools() {
    local d=$S/$1; shift
    "$d/configure" --build=$TRIPLE --prefix="$P" --libdir="$P/lib" --disable-static "$@"
    make
    make_install
}
# For a source that builds only where it is: a copy, and make's ARGS.
make_() {
    local n=$1; shift
    cp -a "$S/$n/." .
    make "$@"
}
# For one that writes files among its sources.
in_copy() {
    local n=$1; shift
    cp -a "$S/$n/." .
    ./configure --build=$TRIPLE --prefix="$P" --libdir="$P/lib" --disable-static "$@"
    make
    make_install
}
# A source without a configure: made by the distribution's autotools, in a copy.
autoreconf_() {
    local n=$1; shift
    cp -a "$S/$n/." .
    env -u ACLOCAL -u AUTOCONF -u AUTOMAKE -u AUTOHEADER autoreconf -fi
    ./configure --build=$TRIPLE --prefix="$P" --libdir="$P/lib" --disable-static "$@"
    make
    make_install
}
# For C from before C23, which is this compiler's default.
c17() { export CFLAGS="$CFLAGS -std=gnu17"; "$@"; }
cm() { local n=$1; shift; module "$n" cmake_ "$n" "$@"; }
ms() { local n=$1; shift; module "$n" meson_ "$n" "$@"; }
ac() { local n=$1; shift; module "$n" autotools "$n" "$@"; }
qt() { local n=$1; shift; module "$n" cmake_ "$n" "${qt_args[@]}" "$@"; }
kf() { local n=$1; shift; module "$n" cmake_ "$n" "${kf_args[@]}" "$@"; }

# What this compiler links finds its libraries by itself, installed or not; "/."
# keeps these paths apart from the ones that CMake replaces when it installs.
gcc_specs() {
    "$T/bin/gcc" -dumpspecs |
        sed "/^\*link:/{n;s|^|-rpath $P/lib/. -rpath $T/lib64/. |}" > "$T/lib/gcc/$TRIPLE/16.2.0/specs"
    # LIBRARY_PATH comes before this distribution's libraries only by this name
    mkdir -p "$P"/{bin,include,lib,share}
    ln -sfn lib "$P/lib64"
}
tool() { local n=$1; shift; "$S/$n/configure" -q --build=$TRIPLE --prefix="$T" --disable-nls "$@"; make; make_install; }
ninja_() {
    python3 "$S/ninja/configure.py" --bootstrap
    install -m 755 ninja "$T/bin/"
}
cmake_bootstrap() {
    "$S/cmake/bootstrap" --prefix="$T" -- -DCMAKE_USE_OPENSSL=OFF -DBUILD_TESTING=OFF \
        -DCMAKE_BUILD_TYPE=Release -DCMAKE_C_FLAGS_RELEASE=-O2 -DCMAKE_CXX_FLAGS_RELEASE=-O2
    make
    make_install
}
meson_run() {
    printf '#!/bin/sh\nexec python3 %s/meson/meson.py "$@"\n' "$S" > "$T/bin/meson"
    chmod +x "$T/bin/meson"
}

bzip2() {
    make_ bzip2 -f Makefile-libbz2_so CFLAGS="-O2 -fPIC -D_FILE_OFFSET_BITS=64"
    install -m 644 bzlib.h "$P/include/"
    install -m 755 libbz2.so.1.0.8 "$P/lib/"
    ln -sf libbz2.so.1.0.8 "$P/lib/libbz2.so.1.0"
    ln -sf libbz2.so.1.0.8 "$P/lib/libbz2.so"
}
openssl() {
    "$S/openssl/Configure" linux-x86_64 --prefix="$P" --libdir=lib --openssldir="$P/etc/ssl" shared no-tests no-docs
    make
    make install_sw install_ssldirs
}
lmdb() {
    cp -a "$S/lmdb/." .
    make -C libraries/liblmdb prefix="$P" CC=gcc install
}
# Qt asks for a column's table
sqlite() {
    export CFLAGS="$CFLAGS -DSQLITE_ENABLE_COLUMN_METADATA=1"
    autotools sqlite
}
icu() {
    "$S/icu/source/configure" --build=$TRIPLE --prefix="$P" --libdir="$P/lib" --disable-static --disable-tests --disable-samples
    make
    make_install
}
boost() { cp -r "$S/boost/boost" "$P/include/"; }
libcap() {
    cp -a "$S/libcap/." .
    make prefix="$P" lib=lib GOLANG=no PAM_CAP=no RAISE_SETFCAP=no CC=gcc BUILD_CC=gcc install
}
lm_sensors() {
    cp -a "$S/lm-sensors/." .
    make PREFIX="$P" LIBDIR="$P/lib" ETCDIR="$P/etc" MANDIR="$P/share/man" CC=gcc BUILD_STATIC_LIB=0 user
    make PREFIX="$P" LIBDIR="$P/lib" ETCDIR="$P/etc" MANDIR="$P/share/man" CC=gcc BUILD_STATIC_LIB=0 user_install
}
hwdata() {
    cp -a "$S/hwdata/." .
    ./configure --prefix="$P" --datadir="$P/share" --disable-blacklist
    make_install
}
ffmpeg() {
    "$S/ffmpeg/configure" --prefix="$P" --libdir="$P/lib" --cc=gcc --cxx=g++ --disable-static --enable-shared \
        --disable-doc --disable-programs --disable-debug --disable-autodetect --enable-zlib --enable-libdrm \
        --enable-vaapi --optflags=-O2
    make
    make_install
}
# Only the library, for Qt and what prints through it.
cups() {
    in_copy cups --with-components=libcups --with-tls=openssl --disable-dbus --disable-systemd --disable-avahi \
        --with-dnssd=no --disable-libusb --disable-gssapi --disable-pam
}
cargo_config() {
    mkdir -p "$HOME/.cargo"
    printf '[source.crates-io]\nreplace-with = "tree"\n[source.tree]\ndirectory = "%s/vendor"\n[net]\noffline = true\n' \
        "$S" > "$HOME/.cargo/config.toml"
}

build_tools() {
    module gcc-specs gcc_specs
    module m4 tool m4
    module make tool make
    module nasm tool nasm
    module pkgconf tool pkgconf --with-pkg-config-dir="$P/lib/pkgconfig:$P/share/pkgconfig"
    module ninja ninja_
    module cmake cmake_bootstrap
    module meson meson_run
}

# meson options NAME...=enabled: for a source that has them all on by default
enabled() { printf -- '-D%s=enabled ' "$@"; }

build_libraries() {
    # the C library's near kin
    ac libxcrypt
    module bzip2 bzip2
    cm zlib -DZLIB_BUILD_TESTING=OFF -DZLIB_BUILD_STATIC=OFF
    ac xz --disable-doc
    module zstd cmake_ zstd/build/cmake -DZSTD_BUILD_STATIC=OFF -DZSTD_BUILD_PROGRAMS=OFF
    cm brotli
    module openssl openssl
    ac expat --without-docbook
    ac libffi --disable-docs
    ac pcre2 --enable-pcre2-16 --enable-jit
    ac attr
    ac acl
    module libcap libcap
    ac libpng
    cm libjpeg-turbo -DENABLE_STATIC=OFF
    # shellcheck disable=SC2046
    ms libxml2 $(enabled c14n catalog debugging html http iconv iso8859x modules output pattern push reader regexps \
        relaxng sax1 schemas schematron threads valid writer xinclude xpath xptr zlib)
    ac libxslt --without-python
    ac util-linux --disable-all-programs --enable-libuuid --enable-libblkid --enable-libmount --enable-libsmartcols \
        --without-python --without-systemd --disable-makeinstall-chown --disable-asciidoc
    ms pam -Dvendordir="$P/share/pam" -Dpam_unix=enabled -Dexamples=false
    ms glib -Dtests=false -Dintrospection=disabled -Dnls=disabled -Dlibmount=enabled
    ms dbus -Depoll=enabled -Dinotify=enabled -Dtools=true
    ac libgpg-error
    ac libgcrypt --disable-doc
    ms libsecret -Dcrypto=libgcrypt -Dintrospection=false -Dvapi=false -Dgtk_doc=false -Dmanpage=false
    module gmp-shared c17 autotools gmp --enable-cxx
    module mpfr-shared autotools mpfr
    module lmdb lmdb
    module sqlite sqlite
    module icu icu
    cm double-conversion
    cm md4c
    module boost boost
    ac libtool
    ac eudev --disable-manpages
    ms libgudev -Dintrospection=disabled -Dvapi=disabled -Dtests=disabled
    ms freetype -Dzlib=enabled -Dpng=enabled -Dbrotli=enabled -Dharfbuzz=disabled
    ms harfbuzz -Dfreetype=enabled -Dglib=enabled -Dicu=enabled -Dtests=disabled -Ddocs=disabled
    ms fontconfig -Dtools=enabled -Dcache-build=disabled
    ac lcms2
    ms pixman -Dtests=disabled
    module hwdata hwdata
    ms iso-codes
    ms shared-mime-info -Dbuild-spec=false -Dbuild-tests=false
    ms hicolor-icon-theme

    # X11
    ms xorgproto
    ac xcb-proto
    ac libXau
    ac libXdmcp
    ac xtrans
    ac libxcb --enable-xinput --enable-xkb --disable-devel-docs
    ac libX11 --disable-specs
    local n
    for n in libXext libXfixes libXrender libXi libXrandr libXcursor libXtst libXcomposite libXdamage \
        libXinerama libXScrnSaver libICE libSM libXft libXres libXxf86vm libxshmfence libfontenc libXfont2 \
        xcb-util xcb-util-image xcb-util-keysyms xcb-util-renderutil xcb-util-wm xcb-util-cursor; do
        ac $n --disable-specs --disable-docs --disable-devel-docs
    done
    ms libxkbfile
    ms libxcvt
    ms xkeyboard-config

    # Wayland, graphics, input
    ms wayland -Ddocumentation=false -Dtests=false -Ddtd_validation=false
    ms wayland-protocols -Dtests=false
    ms libxkbcommon -Denable-wayland=true -Denable-x11=true -Denable-docs=false -Denable-xkbregistry=true
    ms libdrm -Dtests=false
    ms libva -Dwith_x11=yes -Dwith_wayland=yes -Dwith_glx=no
    ms mesa -Dgallium-drivers=softpipe -Dvulkan-drivers= -Dllvm=disabled -Dplatforms=x11,wayland \
        -Dglx=dri -Degl=enabled -Dgles1=disabled -Dgles2=enabled -Dgbm=enabled -Dglvnd=disabled -Dzstd=enabled
    ms libepoxy -Dtests=false
    cm vulkan-headers
    cm vulkan-loader -DBUILD_TESTS=OFF
    ms libdisplay-info
    ac mtdev
    ms libevdev -Dtests=disabled -Ddocumentation=disabled
    ms libwacom -Dtests=disabled -Ddocumentation=disabled
    ms libinput -Dtests=false -Ddocumentation=false -Ddebug-gui=false
    ms libei -Dlibei=enabled -Dlibeis=enabled
    module xkbcomp autotools xkbcomp
    ac libtirpc --disable-gssapi
    ms xwayland -Dxkb_dir="$P/share/X11/xkb" -Dxkb_bin_dir="$P/bin" -Dglamor=true -Ddri3=true

    # sound and video
    module alsa-lib in_copy alsa-lib --disable-python
    ac libogg
    ac libvorbis
    module libsndfile c17 autotools libsndfile --disable-external-libs --disable-mpeg --disable-full-suite
    ms pulseaudio -Ddaemon=false -Ddoxygen=false -Dman=false -Dtests=false -Ddatabase=simple -Dglib=enabled \
        -Dbashcompletiondir=no -Dzshcompletiondir=no
    ac libcanberra --disable-lynx --disable-gtk --disable-gtk3 --disable-oss --disable-gstreamer --disable-tdb
    ms pipewire -Dtests=disabled -Dexamples=disabled -Dsession-managers=[] -Dudevrulesdir="$P/lib/udev/rules.d" -Ddbus=enabled -Dalsa=enabled \
        -Dspa-plugins=enabled -Dsupport=enabled -Daudioconvert=enabled -Daudiomixer=enabled -Dcontrol=enabled \
        -Dvideoconvert=enabled -Dudev=enabled -Dv4l2=enabled -Dsndfile=enabled -Dpw-cat=enabled -Dlibpulse=enabled
    module ffmpeg ffmpeg
    cm taglib

    # the system's services, and the rest
    ms polkit -Dlibs-only=true -Dintrospection=false -Dsession_tracking=ConsoleKit -Dtests=false -Dman=false -Dgtk_doc=false
    ac libnl --disable-cli
    module libndp autoreconf_ libndp
    module lm-sensors lm_sensors
    ac libpcap --disable-dbus --disable-usb --disable-bluetooth --disable-rdma
    ms networkmanager -Dintrospection=false -Dsystemdsystemunitdir=no -Dsystemdsystemgeneratordir=no -Dsystemd_journal=false -Dsession_tracking=no \
        -Dselinux=false -Dlibaudit=no -Dpolkit=false -Dmodem_manager=false -Dppp=false -Dovs=false -Dofono=false \
        -Dcrypto=null -Dtests=no -Dnmtui=false -Dnmcli=false -Dnm_cloud_setup=false -Dvapi=false -Ddocs=false \
        -Dman=false -Dqt=false -Dwext=false -Dteamdctl=false -Dconcheck=false -Dlibpsl=false -Dreadline=none \
        -Dsuspend_resume=consolekit -Debpf=false -Dnbft=false -Dclat=false -Difupdown=false -Dudev_dir=no
    ms modemmanager -Dintrospection=false -Dvapi=false -Dsystemdsystemunitdir=no -Dsystemd_suspend_resume=false \
        -Dsystemd_journal=false -Dpolkit=no -Dmbim=false -Dqmi=false -Dqrtr=false -Dman=false -Dtests=false \
        -Dbash_completion=false -Dgtk_doc=false
    ac libqalculate --without-libcurl --without-gnuplot-call --disable-insecure --without-icu --disable-textport
    module cups cups
    ac hunspell
    cm editorconfig
    cm qrencode -DWITH_TOOLS=NO
    cm libdmtx
    cm zxing-cpp -DZXING_EXAMPLES=OFF -DZXING_READERS=ON -DZXING_WRITERS=OLD
    cm exiv2 -DEXIV2_ENABLE_INIH=OFF -DEXIV2_BUILD_SAMPLES=OFF -DEXIV2_BUILD_EXIV2_COMMAND=OFF -DEXIV2_ENABLE_NLS=OFF
}

build_qt() {
    local s=(); local f
    for f in zlib png jpeg freetype harfbuzz pcre2 sqlite doubleconversion textmarkdownreader; do s+=("-DQT_FEATURE_system_$f=ON"); done
    qt qtbase "${s[@]}" -DQT_FEATURE_openssl_linked=ON -DQT_FEATURE_xcb=ON -DQT_FEATURE_xcb_xlib=ON -DQT_FEATURE_icu=ON \
        -DQT_FEATURE_glib=ON -DQT_FEATURE_dbus_linked=ON -DQT_FEATURE_eglfs=ON -DQT_FEATURE_libinput=ON \
        -DQT_FEATURE_vulkan=ON -DQT_FEATURE_journald=OFF -DQT_FEATURE_cups=ON -DQT_FEATURE_gtk3=OFF
    qt qtshadertools
    qt qtsvg
    qt qtimageformats
    qt qtdeclarative
    qt qtwayland
    qt qttools -DQT_FEATURE_clang=OFF -DQT_FEATURE_assistant=OFF -DQT_FEATURE_qdoc=OFF
    qt qt5compat
    qt qtwebsockets
    qt qtquicktimeline
    qt qtquick3d
    qt qtmultimedia -DQT_FEATURE_gstreamer=OFF
    qt qtspeech
    qt qtpositioning
    qt qtlocation
    qt qtsensors
    qt qtgraphs
    qt qtvirtualkeyboard
}

build_frameworks() {
    local n
    kf extra-cmake-modules -DBUILD_HTML_DOCS=OFF -DBUILD_MAN_DOCS=OFF -DBUILD_QTHELP_DOCS=OFF
    kf plasma-wayland-protocols
    kf polkit-qt-1
    kf qca -DQT6=ON -DBUILD_WITH_QT6=ON -DBUILD_PLUGINS="ossl;gcrypt" -DBUILD_TESTS=OFF -DBUILD_TOOLS=OFF -DUSE_RELATIVE_PATHS=OFF
    kf qcoro -DUSE_QT_VERSION=6 -DQCORO_BUILD_EXAMPLES=OFF
    kf qtkeychain -DBUILD_WITH_QT6=ON -DLIBSECRET_SUPPORT=OFF -DBUILD_TRANSLATIONS=OFF
    kf pulseaudio-qt
    for n in karchive kcodecs kconfig kcoreaddons kdbusaddons kguiaddons ki18n kitemmodels kitemviews \
        kwidgetsaddons kwindowsystem solid sonnet threadweaver attica syntax-highlighting kidletime kholidays \
        kglobalaccel; do
        [[ ! -d $S/$n ]] || kf $n
    done
    kf breeze-icons -DBINARY_ICONS_RESOURCE=OFF
    kf kdoctools -DDocBookXML4_DTD_DIR=/usr/share/xml/docbook/schema/dtd/4.5 \
        -DDocBookXSL_DIR=/usr/share/xml/docbook/stylesheet/docbook-xsl
    for n in kauth kcrash kcolorscheme kcompletion kunitconversion syndication kpackage kservice kpty kdesu \
        kconfigwidgets kiconthemes knotifications kjobwidgets ktextwidgets kstatusnotifieritem kxmlgui kbookmarks \
        kdnssd kuserfeedback kwallet kio kirigami ksvg kdeclarative kcmutils knewstuff kparts frameworkintegration \
        krunner kquickcharts knotifyconfig kded kfilemetadata baloo prison purpose qqc2-desktop-style ktexteditor \
        kimageformats bluez-qt networkmanager-qt modemmanager-qt \
        libqaccessibilityclient kirigami-addons libkexiv2; do
        kf $n
    done
}

build_plasma() {
    local n rust=(-DRust_COMPILER=/usr/bin/rustc-1.97 -DRust_CARGO=/usr/bin/cargo-1.97)
    module cargo-config cargo_config
    cm corrosion -DCORROSION_INSTALL_ONLY=ON "${rust[@]}"
    kf cxx-rust-cssparser "${rust[@]}"
    for n in kdecoration libkscreen kwayland plasma-activities plasma-activities-stats layer-shell-qt libplasma \
        kpipewire kglobalacceld kscreenlocker knighttime aurorae breeze milou libksysguard ksystemstats \
        ocean-sound-theme union qqc2-breeze-style kactivitymanagerd plasma5support kwin kde-cli-tools \
        plasma-workspace plasma-integration systemsettings kmenuedit polkit-kde-agent-1 powerdevil plasma-desktop \
        plasma-pa bluedevil kinfocenter kscreen ksshaskpass kwrited kwallet-pam \
        plasma-systemmonitor plasma-keyboard oxygen dolphin; do
        kf $n
    done
    kf plasma-nm -DBUILD_OPENCONNECT=OFF
    kf kio-extras -DWITH_LIBPROXY=OFF
    kf xdg-desktop-portal-kde
    cm freerdp -DWITH_X11=OFF -DWITH_WAYLAND=OFF -DWITH_CLIENT=OFF -DWITH_CLIENT_COMMON=ON -DWITH_CLIENT_SDL=OFF \
        -DWITH_SERVER=ON -DWITH_SHADOW=OFF -DWITH_PROXY=OFF -DWITH_PLATFORM_SERVER=OFF -DWITH_SAMPLE=OFF -DWITH_FFMPEG=ON \
        -DWITH_SWSCALE=ON -DWITH_CUPS=OFF -DWITH_FUSE=OFF -DWITH_KRB5=OFF -DWITH_PCSC=OFF -DWITH_PKCS11=OFF \
        -DWITH_SYSTEMD=OFF -DWITH_MANPAGES=OFF -DWITH_ALSA=OFF -DWITH_PULSE=OFF -DWITH_OSS=OFF -DCHANNEL_URBDRC=OFF \
        -DWITH_JSON_DISABLED=ON -DWITH_WINPR_TOOLS=ON -DWITH_CCACHE=OFF -DUSE_VERSION_FROM_GIT_TAG=OFF
    kf krdp
    kf konsole -DWITH_LIBSSH=OFF -DENABLE_PLUGIN_SSHMANAGER=OFF
}

build_kde() {
    build_tools
    build_libraries
    build_qt
    build_frameworks
    build_plasma
}

check_kde() {
    kde_environment
    "$P/bin/kwin_wayland" --version
    "$P/bin/plasmashell" --version
    # whose libraries do all the programs, libraries and plugins get?
    local f=$B/ldd
    rm -rf "$f" "$f".*
    find "$P" -type f \( -name '*.so*' -o -perm -u+x \) -print0 |
        xargs -0 -P "$(nproc)" -n 20 bash -c 'for f; do
            [[ $(head -c 4 "$f" | tr -d "\0") != $'"'\\x7fELF'"' ]] || ldd "$f" 2> /dev/null | sed "s|^|$f |"
        done > "$0.$$"' "$f"
    cat "$f".* > "$f"
    echo "$(cut -d' ' -f1 "$f" | sort -u | wc -l) programs, libraries and plugins; from outside of the tree they load"
    awk -v w="$W/" '/not found/ { print $2, "not found, for", $1 }
        $3 == "=>" && $4 != "not" && index($4, w) != 1 { n[$4]++ } END { for (l in n) print n[l], l }' "$f" | sort -rn
    ! grep -q 'not found' "$f"
    echo "kde: ok"
}
