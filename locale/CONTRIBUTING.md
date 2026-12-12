# Contributing OxiFlash Translations (`locale/`)

OxiFlash uses GNU `gettext` (`locale/oxiflash.pot` and `locale/<lang>/LC_MESSAGES/oxiflash.{po,mo}`).

## Extracting Strings

Run from the repository root after adding or editing `_("...")` UI strings:

```sh
xgettext --language=Python --keyword=_ --from-code=UTF-8 \
  --package-name=oxiflash --package-version=0.4.0 \
  --output=locale/oxiflash.pot oxiflash/*.py
```

## Updating Existing Catalogs

```sh
for lang in es fr de hi; do
  msgmerge --update "locale/${lang}/LC_MESSAGES/oxiflash.po" locale/oxiflash.pot
  msgfmt --check -o "locale/${lang}/LC_MESSAGES/oxiflash.mo" "locale/${lang}/LC_MESSAGES/oxiflash.po"
done
```

## Adding a New Language

1. Initialize the `.po` file:
   ```sh
   mkdir -p locale/<lang>/LC_MESSAGES
   msginit --no-translator --input=locale/oxiflash.pot \
     --locale=<lang>.UTF-8 \
     --output-file=locale/<lang>/LC_MESSAGES/oxiflash.po
   ```
2. Translate all `msgstr` entries (keep `{}` format placeholders and `_` GTK mnemonics intact).
3. Compile and validate:
   ```sh
   msgfmt --check -o locale/<lang>/LC_MESSAGES/oxiflash.mo locale/<lang>/LC_MESSAGES/oxiflash.po
   ```
4. Register `("<lang>", "<Native Name>")` in `SUPPORTED_LANGUAGES` inside `oxiflash/i18n.py`.
