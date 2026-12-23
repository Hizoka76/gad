#include "i18n.h"
// Implémentation de la fenêtre Gad, séparée par responsabilité.
#include "window.h"
#include "bridge.h"
#include <condition_variable>
#include <memory>
#include <mutex>
#include <thread>

namespace {
/// Informations lues hors du fil graphique ; aucun objet Qt partagé avec la fenêtre.
struct ConflictFacts {
    std::mutex mutex;std::condition_variable ready;bool done=false;
    bool link=false,exists=false,directory=false;QString target;qint64 size=0;QDateTime modified;
};
QString conflictDetails(const ConflictFacts &facts) {
    QString details;
    if(facts.link)details=GAD_TR("Symbolic link → ")+facts.target;
    else if(!facts.exists)details=GAD_TR("File unavailable");
    else if(facts.directory)details=GAD_TR("Folder");
    else details=GAD_TR("Size: ")+bytes(facts.size);
    if(facts.modified.isValid())details+=GAD_TR("\nModified: ")+QLocale().toString(facts.modified,QLocale::ShortFormat);
    return details;
}
}
/// Lit les métadonnées lors du changement de conflit, pas à chaque tick de progression.
/// Un volume réseau muet peut bloquer cette lecture sans limite : la fenêtre ne l’attend que brièvement.
void Window::populateConflictFile(ConflictFilePanel &panel, const QString &path, const QString &displayPath){
    panel.name->setText(QFileInfo(path).fileName());
    panel.path->setText(displayPath.isEmpty()?path:displayPath);
    panel.path->setToolTip(panel.path->text());
    delete panel.metadata->findChild<QTimer *>("conflictMetadataTimer");
    const auto facts=std::make_shared<ConflictFacts>();
    std::thread([facts,path]{
        const QFileInfo file(path);const bool link=file.isSymLink(),exists=file.exists(),directory=file.isDir();
        const auto target=file.symLinkTarget();const auto size=file.size();const auto modified=file.lastModified();
        const std::lock_guard<std::mutex> lock(facts->mutex);
        facts->link=link;facts->exists=exists;facts->directory=directory;facts->target=target;facts->size=size;facts->modified=modified;
        facts->done=true;facts->ready.notify_all();
    }).detach();
    {
        std::unique_lock<std::mutex> lock(facts->mutex);
        if(facts->ready.wait_for(lock,std::chrono::milliseconds(150),[&]{return facts->done;})){panel.metadata->setText(conflictDetails(*facts));return;}
    }
    panel.metadata->setText(QStringLiteral("…"));
    auto *timer=new QTimer(panel.metadata);timer->setObjectName("conflictMetadataTimer");timer->setInterval(200);
    connect(timer,&QTimer::timeout,panel.metadata,[timer,facts,metadata=panel.metadata]{
        const std::lock_guard<std::mutex> lock(facts->mutex);if(!facts->done)return;
        metadata->setText(conflictDetails(*facts));timer->stop();timer->deleteLater();
    });
    timer->start();
}

/// Affiche le conflit choisi et remet le choix « tous les suivants » à zéro pour une nouvelle ligne.
void Window::displayConflict(){
    const int position = conflictSelector->currentIndex();
    if (position < 0 || position >= pendingConflicts.size()) return;
    const auto entry = pendingConflicts[position].toObject();
    const auto key = conflictSelector->currentData().toString();
    conflictJob = entry["job"].toInteger();
    conflictIndex = entry["index"].toInt();
    if (displayedConflictKey == key && displayedConflictLanguage==QLocale().name()) return;
    const bool newConflict=displayedConflictKey!=key;
    displayedConflictLanguage=QLocale().name();
    displayedConflictKey = key;
    if(newConflict)all->setChecked(false);
    all->setText(QString(GAD_TR("Apply this choice to all conflicts in batch #%1")).arg(conflictJob));
    conflictSource.box->setTitle(entry["mode"] == "move" ? GAD_TR("File to move") : GAD_TR("File to copy"));
    populateConflictFile(conflictSource, entry["source"].toString(),entry["source_label"].toString());
    populateConflictFile(conflictDestination, entry["destination"].toString(),entry["destination_label"].toString());
}

/// Conserve la même cible d’action quand un deuxième transfert rencontre aussi un conflit.
void Window::updateConflictPanel(const QJsonArray &entries){
    const auto selectedKey = displayedConflictKey;
    pendingConflicts = entries;
    const QSignalBlocker blocker(conflictSelector);
    QStringList keys, labels;
    // Des milliers de conflits peuvent attendre ensemble : le titre les compte tous, la liste montre les premiers.
    constexpr int shown = 200;
    for (const auto &value : entries) {
        if (keys.size() == shown) break;
        const auto entry = value.toObject();
        keys.append(QString("%1/%2").arg(entry["job"].toInteger()).arg(entry["index"].toInt()));
        labels.append(QString(GAD_TR("Batch #%1 — %2")).arg(entry["job"].toInteger()).arg(QFileInfo(entry["source"].toString()).fileName()));
    }
    bool changed=conflictSelector->count()!=keys.size();
    for(int i=0;!changed && i<keys.size();++i)changed=conflictSelector->itemData(i).toString()!=keys[i] || conflictSelector->itemText(i)!=labels[i];
    // Conserver le modèle évite de fermer le menu déroulant à chaque tick de progression.
    if(changed) {
        conflictSelector->clear();
        for(int i=0;i<keys.size();++i)conflictSelector->addItem(labels[i],keys[i]);
    }
    const int previous = conflictSelector->findData(selectedKey);
    if (!entries.isEmpty()) conflictSelector->setCurrentIndex(previous >= 0 ? previous : 0);
    conflictSelector->setVisible(entries.size() > 1);
    conflictTitle->setText(entries.size()==1 ? GAD_TR("A file already exists") : QString(GAD_TR("%1 filename conflicts to resolve")).arg(entries.size()));
    if (entries.isEmpty()) {
        conflictJob = 0; conflictIndex = -1; displayedConflictKey.clear();
    } else displayConflict();
    conflictBox->setVisible(!entries.isEmpty());
}

/// Construit une carte de comparaison dont les textes restent copiables et sans interprétation HTML.
ConflictFilePanel Window::makeConflictFilePanel(std::function<QString()> title, const QString &prefix){
    ConflictFilePanel panel;
    panel.box = I18n::localized(new QGroupBox(QString(),conflictBox),"title",std::move(title));
    auto *layout = new QVBoxLayout(panel.box);
    panel.name = new QLabel;
    panel.path = new QLabel;
    panel.metadata = new QLabel;
    panel.name->setObjectName(prefix + "Name");
    panel.path->setObjectName(prefix + "Path");
    panel.metadata->setObjectName(prefix + "Metadata");
    auto font = panel.name->font(); font.setBold(true); panel.name->setFont(font);
    for (auto *label : {panel.name, panel.path, panel.metadata}) {
        label->setTextFormat(Qt::PlainText);
        label->setWordWrap(true);
        label->setTextInteractionFlags(Qt::TextSelectableByMouse | Qt::TextSelectableByKeyboard);
        label->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
        layout->addWidget(label);
    }
    return panel;
}

