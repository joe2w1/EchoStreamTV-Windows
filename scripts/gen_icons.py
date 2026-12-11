import argparse
import sys
from pathlib import Path

DEFAULT_OUT_DIR = Path(__file__).resolve().parent.parent / "src-tauri" / "icons"
TARGET_FILES = ("32x32.png", "128x128.png", "128x128@2x.png", "icon.png", "icon.ico")
PNG_SIZES = [
    (32, "32x32.png"),
    (128, "128x128.png"),
    (256, "128x128@2x.png"),
    (512, "icon.png"),
]
ICO_SIZES = [16, 32, 48, 64, 128, 256]


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Generate Tauri PNG/ICO icons from an explicit source brand PNG."
    )
    parser.add_argument(
        "--source",
        required=True,
        help="Path to the official source brand PNG.",
    )
    parser.add_argument(
        "--out",
        default=str(DEFAULT_OUT_DIR),
        help="Output icons directory (default: src-tauri/icons).",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Overwrite existing icon files in the output directory.",
    )
    args = parser.parse_args()

    source_path = Path(args.source).resolve()
    if not source_path.is_file() or source_path.suffix.lower() != ".png":
        print(
            f"ERROR: --source must be an existing .png file (got: {args.source})",
            file=sys.stderr,
        )
        return 1

    out_dir = Path(args.out).resolve()
    existing = [name for name in TARGET_FILES if (out_dir / name).exists()]
    if existing and not args.force:
        print(
            f"ERROR: Target icon(s) already exist in {out_dir}: {', '.join(existing)}. "
            "Pass --force to overwrite.",
            file=sys.stderr,
        )
        return 1

    try:
        from PIL import Image
    except ImportError:
        print(
            "ERROR: Pillow is not installed. Run `pip install pillow` or use `npx tauri icon <source>`.",
            file=sys.stderr,
        )
        return 1

    out_dir.mkdir(parents=True, exist_ok=True)
    with Image.open(source_path) as img:
        rgba = img.convert("RGBA")
        for size, filename in PNG_SIZES:
            resized = rgba.resize((size, size), Image.Resampling.LANCZOS)
            resized.save(out_dir / filename, format="PNG")

        ico_sizes = [(s, s) for s in ICO_SIZES]
        rgba.save(out_dir / "icon.ico", format="ICO", sizes=ico_sizes)

    print(f"Generated icons in {out_dir} from {source_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
