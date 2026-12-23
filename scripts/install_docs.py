"""Installe les guides HTML/Markdown déjà générés et les images des sources Markdown."""
import json
from atomic_files import publish_bytes
from pathlib import Path
from doc_catalog import GUIDES, LANGUAGES, portal, runtime_catalog


def uninstall(destination):
    """Retire les seuls fichiers décrits par le catalogue installé ; les documents personnels restent."""
    source=Path(__file__).resolve().parent.parent/'docs'
    catalog=runtime_catalog()
    known=[Path(guide[kind]) for guide in catalog['guides'] for kind in ('html','md')]
    known+=[Path(portal(language)) for language in LANGUAGES]+[Path('catalog.json')]
    known+=[image.relative_to(source) for image in (source/'images').rglob('*') if image.is_file()]
    for relative in known:
        # Un dossier lié ailleurs par la personne n’appartient pas à l’installation.
        if not any((destination/parent).is_symlink() for parent in relative.parents):
            (destination/relative).unlink(missing_ok=True)
    for folder in sorted({parent for relative in known for parent in relative.parents},key=lambda path:-len(path.parts)):
        try:(destination/folder).rmdir()
        except OSError:pass


def install(destination, source=None):
    """Publie les fichiers connus atomiquement et préserve les documents personnels."""
    source=source or Path(__file__).resolve().parent.parent/'docs'
    catalog=runtime_catalog();copied=0
    def copy(relative):
        original=source/relative
        if not original.is_file():return False
        target=destination/relative;target.parent.mkdir(parents=True,exist_ok=True)
        data=original.read_bytes()
        if target.is_symlink() or not target.exists() or target.read_bytes()!=data:
            publish_bytes(target,data)
        return True
    for guide in catalog['guides']:
        for kind in ('html','md'):copied+=int(copy(guide[kind]))
    for language in LANGUAGES:copy(portal(language))
    for image in (source/'images').rglob('*'):
        if image.is_file() and image.suffix in ('.png','.svg','.json'):copy(image.relative_to(source))
    # Retirer uniquement les anciennes éditions générées par Gad, sans suivre un dossier lié.
    old=destination/'pdf'
    if old.is_dir() and not old.is_symlink():
        for guide in GUIDES:
            obsolete=old/(guide.slug+'.pdf')
            if obsolete.is_file() or obsolete.is_symlink():obsolete.unlink()
        try:old.rmdir()
        except OSError:pass
    destination.mkdir(parents=True,exist_ok=True)
    publish_bytes(destination/'catalog.json',(json.dumps(catalog,ensure_ascii=False,indent=2)+'\n').encode('utf-8'))
    print(f'Documentation installée : {copied} fichiers HTML/Markdown')
