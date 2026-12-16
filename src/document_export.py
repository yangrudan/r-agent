"""R's fixed document renderer. Runs inside the approved Bubblewrap shell."""

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unicodedata
import zipfile
from pathlib import Path


def units(text):
    return sum(2 if unicodedata.east_asian_width(c) in "FW" else 1 for c in text)


def presentation(path, outline, pages):
    from pptx import Presentation
    from pptx.dml.color import RGBColor
    from pptx.enum.shapes import MSO_SHAPE
    from pptx.enum.text import MSO_ANCHOR
    from pptx.util import Inches, Pt

    deck = Presentation()
    deck.slide_width, deck.slide_height = Inches(13.333), Inches(7.5)
    deck.core_properties.title = outline["title"]
    for i, (heading, items) in enumerate(zip(outline["sections"], pages), 1):
        slide = deck.slides.add_slide(deck.slide_layouts[6])
        dark = i == 1 or (len(pages) >= 5 and i == len(pages))
        ink, base = ("F2F8FF", "102542") if dark else ("112845", "F3F5F8")
        accent = "63EDCE" if dark else "007766"

        def box(x, y, w, h, color, slide=slide):
            shape = slide.shapes.add_shape(
                MSO_SHAPE.RECTANGLE, *map(Inches, [x, y, w, h])
            )
            shape.fill.solid()
            shape.fill.fore_color.rgb = RGBColor.from_string(color)
            shape.line.fill.background()
            shape.shadow.inherit = False

        def label(x, y, w, h, text, size, color, bold=False, slide=slide):
            frame = slide.shapes.add_textbox(*map(Inches, [x, y, w, h])).text_frame
            frame.margin_left = frame.margin_top = frame.margin_right = (
                frame.margin_bottom
            ) = 0
            frame.word_wrap = True
            frame.vertical_anchor = MSO_ANCHOR.MIDDLE
            para = frame.paragraphs[0]
            para.line_spacing = 1.12
            para.text = text
            para.font.name = "Noto Sans CJK SC"
            para.font.size = Pt(size)
            para.font.bold = bold
            para.font.color.rgb = RGBColor.from_string(color)

        slide.background.fill.solid()
        slide.background.fill.fore_color.rgb = RGBColor.from_string(base)
        label(
            0.72,
            0.28,
            10.4,
            0.58,
            outline["title"],
            13 if units(outline["title"]) < 90 else 10,
            accent,
            True,
        )
        label(11.5, 0.28, 1.4, 0.58, f"{i:02d}  /  {len(pages):02d}", 14, accent, True)
        box(0.72, 0.99, 11.85, 0.015, accent)
        label(
            0.72,
            1.1,
            11.85,
            1.18,
            heading,
            min(36, max(18, 1460 // units(heading))),
            ink,
            True,
        )
        step = 4.45 / len(items)
        for j, item in enumerate(items):
            y = 2.36 + j * step
            box(0.72, y, 11.85, step - 0.11, "1B3757" if dark else "FFFFFF")
            box(0.72, y, 0.055, step - 0.11, accent)
            label(1.01, y, 0.7, step - 0.11, f"{j + 1:02d}", 16, accent, True)
            size = 21 if units(item) < 66 else 17
            label(1.8, y, 10.47, step - 0.11, item, size, ink)
        box(0.72, 7.11, 11.85 * i / len(pages), 0.046, accent)
    deck.save(path)
    slides = Presentation(path).slides
    for slide, title, items in zip(slides, outline["sections"], pages):
        texts = {shape.text for shape in slide.shapes if shape.has_text_frame}
        if not all(t in texts for t in [title, *items]):
            raise ValueError("slide text mismatch")
    if len(slides) != len(pages):
        raise ValueError("slide count mismatch")


def report(path, outline, pages):
    from docx import Document
    from docx.shared import Pt

    doc = Document()
    doc.styles["Normal"].font.size = Pt(12)
    doc.add_heading(outline["title"], 0)
    for heading, items in zip(outline["sections"], pages):
        doc.add_heading(heading, 1)
        for item in items:
            doc.add_paragraph(item)
    doc.save(path)
    if [p.text for p in Document(path).paragraphs] != [p.text for p in doc.paragraphs]:
        raise ValueError("paragraph count mismatch")


def workbook(path, outline, pages):
    from openpyxl import Workbook, load_workbook
    from openpyxl.styles import Alignment, Font, PatternFill
    from openpyxl.utils import get_column_letter

    book = Workbook()
    book.remove(book.active)
    for index, (title, items) in enumerate(zip(outline["sections"], pages), 1):
        sheet = book.create_sheet(
            str(index) + " " + re.sub(r"[:\\/?*\[\]]", "-", title)[:26]
        )
        sheet.freeze_panes = "A2"
        for i, item in enumerate(items, 1):
            for j, value in enumerate(item.split("|"), 1):
                cell = sheet.cell(i, j, value.strip())
                cell.data_type = "s"
                cell.alignment = Alignment(wrap_text=True, vertical="center")
                cell.font = Font(bold=i == 1, color="FFFFFF" if i == 1 else "102542")
                cell.fill = PatternFill(
                    "solid", fgColor="102542" if i == 1 else "E8F6F3"
                )
                sheet.column_dimensions[get_column_letter(j)].width = 28
            sheet.row_dimensions[i].height = 48
    book.save(path)
    checked = load_workbook(path, read_only=True)
    for sheet, items in zip(checked.worksheets, pages):
        actual = list(sheet.values)
        for index, line in enumerate(items):
            fields = [f.strip() or None for f in line.split("|")]
            if list(actual[index][: len(fields)]) != fields:
                raise ValueError("sheet content mismatch")
    if len(checked.worksheets) != len(pages):
        raise ValueError("sheet count mismatch")


def portable_pdf(path, outline, pages):
    from reportlab.lib.colors import HexColor
    from reportlab.pdfbase import pdfmetrics
    from reportlab.pdfbase.cidfonts import UnicodeCIDFont
    from reportlab.pdfgen.canvas import Canvas

    font = "STSong-Light"
    pdfmetrics.registerFont(UnicodeCIDFont(font))
    canvas = Canvas(str(path), pagesize=(595, 842))
    canvas.setTitle(outline["title"])
    for n, (title, lines) in enumerate(zip(outline["sections"], pages), 1):
        y = 775
        for text, size, color in [
            (outline["title"], 12, "#007766"),
            (f"{n:02d}   {title}", 22, "#102542"),
        ] + [(v, 14, "#193857") for v in lines]:
            row = ""
            for ch in text + "\n":
                if ch == "\n" or pdfmetrics.stringWidth(row + ch, font, size) > 484:
                    if y < 65:
                        canvas.showPage()
                        y = 775
                    canvas.setFillColor(HexColor(color))
                    canvas.setFont(font, size)
                    canvas.drawString(54, y, row)
                    y -= size * 1.6
                    row = ""
                row += ch
            y -= 12
        canvas.showPage()
    canvas.save()


def render_check(source, root, fmt, outline, pages):
    if fmt != ".pdf":
        if not shutil.which("libreoffice") or not shutil.which("pdftotext"):
            return None
        # Some hosts ship the launcher but no application filters.
        lib = Path("/usr/lib/libreoffice/program")
        module = {".pptx": "libsdlo.so", ".docx": "libswlo.so", ".xlsx": "libsclo.so"}[
            fmt
        ]
        if lib.is_dir() and not (lib / module).exists():
            return None
        subprocess.run(
            [
                "libreoffice",
                "-env:UserInstallation=" + (root / "profile").as_uri(),
                "--headless",
                "--convert-to",
                "pdf",
                "--outdir",
                str(root),
                str(source),
            ],
            env=dict(
                os.environ,
                HOME=str(root),
                LANG="C.UTF-8",
                LC_ALL="C.UTF-8",
                SAL_USE_VCLPLUGIN="svp",
                MAX_CONCURRENCY="2",
            ),
            stdout=subprocess.DEVNULL,
            timeout=55,
            check=True,
        )
    pdf = root / "output.pdf"
    text = subprocess.check_output(["pdftotext", str(pdf), "-"], timeout=10).decode()
    rendered = [s for s in text.split("\f") if s.strip()]
    if not rendered or (fmt == ".pptx" and len(rendered) != len(pages)):
        raise ValueError("empty or incomplete document")
    if fmt == ".pptx":
        for i, (page, title) in enumerate(zip(rendered, outline["sections"]), 1):
            if "".join(title.split()) not in "".join(page.split()):
                raise ValueError(f"missing slide title {i}")
    if fmt == ".pdf" and len(rendered) < len(pages):
        raise ValueError("missing PDF chapters")
    return len(rendered)


def main():
    draft = json.load(sys.stdin)
    outline, pages = draft["outline"], draft["pages"]
    dest = Path(outline["path"])
    fmt = dest.suffix.lower()
    if dest.is_absolute() or ".." in dest.parts or dest.exists() or dest.is_symlink():
        raise ValueError("destination must be a new relative file")
    with tempfile.TemporaryDirectory(dir="/tmp") as temp:
        root = Path(temp)
        source = root / ("output" + fmt)
        {
            ".pptx": presentation,
            ".docx": report,
            ".xlsx": workbook,
            ".pdf": portable_pdf,
        }[fmt](source, outline, pages)
        if fmt != ".pdf":
            with zipfile.ZipFile(source) as archive:
                if archive.testzip() is not None:
                    raise ValueError("broken Office container")
        count = render_check(source, root, fmt, outline, pages)
        content = source.read_bytes()
        if not 0 < len(content) <= 16 * 1024 * 1024:
            raise ValueError("invalid document size")
        # Publish a complete file with a no-overwrite link on the destination filesystem.
        parent = dest.parent.resolve()
        parent.relative_to(Path.cwd())
        with tempfile.NamedTemporaryFile(dir=parent) as out:
            out.write(content)
            out.flush()
            os.link(out.name, parent / dest.name)
        print(
            json.dumps(
                {
                    "path": str(dest),
                    "sections": len(pages),
                    "rendered_pages": count,
                    "sha256": hashlib.sha256(content).hexdigest(),
                    "bytes": len(content),
                }
            )
        )


if __name__ == "__main__":
    main()
