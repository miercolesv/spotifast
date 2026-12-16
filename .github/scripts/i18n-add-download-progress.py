#!/usr/bin/env python3
"""Add the collection download progress messages to the translation catalogs.

One-off helper for the download progress, cancel and failure messages: it
inserts each message, with its translation, after the "Could not download
collection" entry of the template and every catalog, and skips a catalog
that already has it. Kept so the change can be reproduced; regenerating the
catalogs with .github/scripts/update-translations.sh does the same for the
template and leaves the translations to fill in.

Usage: .github/scripts/i18n-add-download-progress.py [assets/i18n]
"""

import pathlib
import sys

ANCHOR = 'msgid "Could not download collection: {error}"'

CANCEL = "Cancel download ({done} of {total})"
STOPPED = "Download stopped. Saved {saved} of {total} songs to {path}"
FAILED = "Not downloaded: {songs}"
DOWNLOADING = ("Downloading {count} song", "Downloading {count} songs")

# Per catalog: cancel, (plural forms of downloading), stopped, failed.
TRANSLATIONS = {
    "de-DE": (
        "Laden abbrechen ({done} von {total})",
        ("{count} Lied wird geladen", "{count} Lieder werden geladen"),
        "Laden abgebrochen. {saved} von {total} Liedern in {path} gespeichert",
        "Nicht geladen: {songs}",
    ),
    "es": (
        "Cancelar descarga ({done} de {total})",
        ("Descargando {count} canción", "Descargando {count} canciones"),
        "Descarga detenida. Se guardaron {saved} de {total} canciones en {path}",
        "No descargadas: {songs}",
    ),
    "fr": (
        "Annuler le téléchargement ({done} sur {total})",
        ("Téléchargement de {count} chanson", "Téléchargement de {count} chansons"),
        "Téléchargement arrêté. {saved} chansons sur {total} enregistrées dans {path}",
        "Non téléchargées : {songs}",
    ),
    "it": (
        "Annulla download ({done} di {total})",
        ("Download di {count} brano in corso", "Download di {count} brani in corso"),
        "Download interrotto. Salvati {saved} brani su {total} in {path}",
        "Non scaricati: {songs}",
    ),
    "ja": (
        "ダウンロードをキャンセル（{total}曲中{done}曲）",
        ("{count}曲をダウンロード中",),
        "ダウンロードを停止しました。{total}曲中{saved}曲を{path}に保存しました",
        "ダウンロードできなかった曲: {songs}",
    ),
    "ko": (
        "다운로드 취소 ({total}곡 중 {done}곡)",
        ("{count}곡 다운로드 중",),
        "다운로드를 중지했습니다. {total}곡 중 {saved}곡을 {path}에 저장했습니다",
        "다운로드하지 못한 곡: {songs}",
    ),
    "nl": (
        "Download annuleren ({done} van {total})",
        ("{count} nummer wordt gedownload", "{count} nummers worden gedownload"),
        "Download gestopt. {saved} van {total} nummers opgeslagen in {path}",
        "Niet gedownload: {songs}",
    ),
    "pl": (
        "Anuluj pobieranie ({done} z {total})",
        (
            "Pobieranie {count} utworu",
            "Pobieranie {count} utworów",
            "Pobieranie {count} utworów",
        ),
        "Pobieranie przerwane. Zapisano {saved} z {total} utworów w {path}",
        "Nie pobrano: {songs}",
    ),
    "pt-BR": (
        "Cancelar download ({done} de {total})",
        ("Baixando {count} música", "Baixando {count} músicas"),
        "Download interrompido. {saved} de {total} músicas salvas em {path}",
        "Não baixadas: {songs}",
    ),
    "pt-PT": (
        "Cancelar transferência ({done} de {total})",
        ("A transferir {count} música", "A transferir {count} músicas"),
        "Transferência interrompida. {saved} de {total} músicas guardadas em {path}",
        "Não transferidas: {songs}",
    ),
    "ru": (
        "Отменить скачивание ({done} из {total})",
        (
            "Скачивается {count} песня",
            "Скачиваются {count} песни",
            "Скачиваются {count} песен",
        ),
        "Скачивание остановлено. Сохранено {saved} из {total} песен в {path}",
        "Не скачано: {songs}",
    ),
    "sv": (
        "Avbryt hämtningen ({done} av {total})",
        ("Hämtar {count} låt", "Hämtar {count} låtar"),
        "Hämtningen stoppades. Sparade {saved} av {total} låtar i {path}",
        "Inte hämtade: {songs}",
    ),
    "tr": (
        "İndirmeyi iptal et ({done}/{total})",
        ("{count} şarkı indiriliyor", "{count} şarkı indiriliyor"),
        "İndirme durduruldu. {total} şarkıdan {saved} tanesi {path} konumuna kaydedildi",
        "İndirilemedi: {songs}",
    ),
    "uk": (
        "Скасувати завантаження ({done} із {total})",
        (
            "Завантажується {count} пісня",
            "Завантажуються {count} пісні",
            "Завантажується {count} пісень",
        ),
        "Завантаження зупинено. Збережено {saved} із {total} пісень у {path}",
        "Не завантажено: {songs}",
    ),
    "zh-Hans": (
        "取消下载（{done}/{total}）",
        ("正在下载 {count} 首歌曲",),
        "下载已停止。已将 {total} 首歌曲中的 {saved} 首保存到 {path}",
        "未下载：{songs}",
    ),
    "zh-Hant": (
        "取消下載（{done}/{total}）",
        ("正在下載 {count} 首歌曲",),
        "下載已停止。已將 {total} 首歌曲中的 {saved} 首儲存到 {path}",
        "未下載：{songs}",
    ),
}


def quote(text):
    return '"' + text.replace("\\", "\\\\").replace('"', '\\"') + '"'


def entries(translation, plural_forms):
    """The four entries, translated or (for the template) left empty."""
    cancel, downloading, stopped, failed = translation or ("", ("",) * plural_forms, "", "")
    plural = "\n".join(
        f"msgstr[{index}] {quote(form)}" for index, form in enumerate(downloading)
    )
    return "\n".join(
        [
            "",
            "#: src/ui/widgets.rs:1462",
            "#, rust-format",
            f"msgid {quote(CANCEL)}",
            f"msgstr {quote(cancel)}",
            "",
            "#. Translators: {count} is the number of songs an album or playlist download is saving.",
            "#: src/app.rs:3187",
            "#, rust-format",
            f"msgid {quote(DOWNLOADING[0])}",
            f"msgid_plural {quote(DOWNLOADING[1])}",
            plural,
            "",
            "#: src/app.rs:3203",
            "#, rust-format",
            f"msgid {quote(STOPPED)}",
            f"msgstr {quote(stopped)}",
            "",
            "#: src/app.rs:3216",
            "#, rust-format",
            f"msgid {quote(FAILED)}",
            f"msgstr {quote(failed)}",
        ]
    )


def plural_count(text):
    marker = "nplurals="
    at = text.find(marker)
    if at < 0:
        return 2
    digits = "".join(c for c in text[at + len(marker) :][:3] if c.isdigit())
    return int(digits) if digits.isdigit() and digits != "" else 2


def add(path, translation):
    text = path.read_text(encoding="utf-8")
    if f"msgid {quote(CANCEL)}" in text:
        return False
    at = text.find(ANCHOR)
    if at < 0:
        raise SystemExit(f"{path}: no {ANCHOR!r} entry to insert after")
    end = text.find("\n\n", at)
    end = len(text.rstrip("\n")) if end < 0 else end
    forms = plural_count(text)
    if translation and len(translation[1]) != forms:
        raise SystemExit(f"{path}: expected {forms} plural forms")
    path.write_text(text[:end] + "\n" + entries(translation, forms) + text[end:], encoding="utf-8")
    return True


def main():
    folder = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else "assets/i18n")
    changed = add(folder / "spotifast.pot", None)
    for catalog in sorted(folder.glob("*.po")):
        translation = TRANSLATIONS.get(catalog.stem)
        if translation is None:
            raise SystemExit(f"{catalog}: no translations for this catalog")
        changed |= add(catalog, translation)
    print("updated" if changed else "already up to date")


if __name__ == "__main__":
    main()
