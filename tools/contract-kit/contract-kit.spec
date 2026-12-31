# -*- mode: python ; coding: utf-8 -*-
from pathlib import Path

from PyInstaller.utils.hooks import collect_all, copy_metadata


HERE = Path(SPECPATH).resolve()
datas = []
binaries = []
hiddenimports = []

for package in ("docx", "openpyxl", "extract_msg", "olefile", "PIL", "rtfparse", "compressed_rtf"):
    try:
        package_datas, package_binaries, package_hidden = collect_all(package)
        datas += package_datas
        binaries += package_binaries
        hiddenimports += package_hidden
    except Exception as exc:
        print(f"collect_all {package}: {exc}")

for distribution in ("python-docx", "openpyxl", "extract-msg", "Pillow"):
    try:
        datas += copy_metadata(distribution)
    except Exception as exc:
        print(f"copy_metadata {distribution}: {exc}")

a = Analysis(
    [str(HERE / "entrypoint.py")],
    pathex=[str(HERE)],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    hookspath=[],
    hooksconfig={},
    runtime_hooks=[],
    excludes=["pytest", "reportlab", "pdfplumber", "pypdfium2", "pdfminer", "numpy", "pandas", "matplotlib", "IPython", "tkinter"],
    noarchive=False,
    optimize=1,
)
pyz = PYZ(a.pure)
exe = EXE(
    pyz,
    a.scripts,
    a.binaries,
    a.datas,
    [],
    name="contract-kit",
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=False,
    upx_exclude=[],
    runtime_tmpdir=None,
    console=True,
    disable_windowed_traceback=False,
    argv_emulation=False,
    target_arch=None,
    codesign_identity=None,
    entitlements_file=None,
)
