#include "rate_spinbox.h"
#include "i18n.h"
#include "documentation.h"
#include "protocol.h"
// Implémentation de la fenêtre Gad, séparée par responsabilité.
#include "window.h"
#include "bridge.h"
#include <KWindowSystem>
#include <QDesktopServices>
#ifndef GAD_VERSION
#define GAD_VERSION "développement"
#endif
#ifndef GAD_BUILD_DATE
#define GAD_BUILD_DATE ""
#endif

/// Construit les contrôles, menus et connexions de signaux ; les choix persistants sont transmis au moteur.
Window::Window(bool background):deferHiddenTree(background){
    I18n::bindProperty(this,"windowTitle",[]{return GAD_TR("Gad - Advanced Duplication Manager");});
    setWindowIcon(applicationIcon());
    setMinimumSize(1100,600);
    resize(1150, 720);
    auto *body = new QWidget;
    auto *layout = new QVBoxLayout(body);
    layout->setContentsMargins(20, 18, 20, 18);
    layout->setSpacing(12);
    auto *panels = new QHBoxLayout;
    panels->setSpacing(12);
    // La source regroupe les modes d’ajout ; la destination reste une zone distincte et éditable.
    auto *sourceBox = I18n::localized(new QGroupBox(QString()),"title",[=]{return GAD_TR("Source");});
    sourceBox->setObjectName("sourceBox");
    auto *actions = new QHBoxLayout(sourceBox);
    actions->setSpacing(8);
    auto *destinationBox = I18n::localized(new QGroupBox(QString()),"title",[=]{return GAD_TR("Destination");});
    destinationBox->setObjectName("destinationBox");
    auto *destRow = new QHBoxLayout(destinationBox);
    destRow->setSpacing(8);
    destination = new QLineEdit(QDir::homePath());destination->setObjectName("destinationInput");
    I18n::bindProperty(destination,"placeholderText",[=]{return GAD_TR("Local path or sftp://, ftp://, smb://, kdeconnect:// address");});
    I18n::bindProperty(destination,"accessibleName",[=]{return GAD_TR("Destination folder");});
    destRow->addWidget(destination, 1);
    auto *browse = I18n::localized(new QPushButton(QIcon::fromTheme("folder-open"),QString()),"text",[=]{return GAD_TR("Browse…");});
    destRow->addWidget(browse);
    I18n::bindProperty(browse,"toolTip",[]{return GAD_TR("Choose the destination folder.");});
    connect(browse, &QPushButton::clicked, this, [this] {
        const auto path = QFileDialog::getExistingDirectory(this, GAD_TR("Copy destination"), destination->text());
        if (!path.isEmpty()) destination->setText(path);
    });
    // Un seul bouton expose les trois modes d’ajout ; les actions restent traduites à chaud.
    auto *addElements=I18n::localized(new QPushButton(QIcon::fromTheme("list-add"),QString()),"text",[]{return GAD_TR("Add items");});
    addElements->setObjectName("addItemsButton");
    I18n::bindProperty(addElements,"toolTip",[]{return GAD_TR("Add files, a folder or clipboard files to the transfer list.");});
    auto *sourceMenu=new QMenu(addElements);sourceMenu->setObjectName("sourceMenu");sourceMenu->setToolTipsVisible(true);
    addElements->setMenu(sourceMenu);actions->addWidget(addElements);
    auto button = [&](std::function<QString()> text, const QString &icon, auto fn) {
        auto *action=I18n::localized(sourceMenu->addAction(QIcon::fromTheme(icon),QString()),"text",text);
        connect(action,&QAction::triggered,this,fn);return action;
    };
    auto *addFiles=button([]{return GAD_TR("Add files…");}, "list-add", [this] {
        const auto files = QFileDialog::getOpenFileNames(this, GAD_TR("Files to copy")); if (!files.isEmpty()) enqueue(files);
    });
    auto *addFolder=button([]{return GAD_TR("Add folder…");}, "folder-new", [this] {
        const auto dir = QFileDialog::getExistingDirectory(this, GAD_TR("Folder to copy")); if (!dir.isEmpty()) enqueue({dir});
    });
    addFiles->setObjectName("addFilesAction");addFiles->setShortcut(QKeySequence(Qt::CTRL | Qt::SHIFT | Qt::Key_O));addAction(addFiles);
    addFolder->setObjectName("addFolderAction");addFolder->setShortcut(QKeySequence(Qt::CTRL | Qt::Key_O));addAction(addFolder);
    I18n::bindProperty(addFiles,"toolTip",[]{return GAD_TR("Choose files to add to the transfer list.");});
    I18n::bindProperty(addFolder,"toolTip",[]{return GAD_TR("Add a folder and its contents to the transfer list.");});
    auto *paste = button([]{return GAD_TR("Clipboard files");}, "edit-paste", [this] { pasteInto(destination->text()); });
    paste->setObjectName("clipboardFilesAction");
    // Maintenir Ctrl+V ne doit ajouter les fichiers qu’une fois.
    paste->setShortcut(QKeySequence::Paste); paste->setAutoRepeat(false);
    addAction(paste);
    I18n::bindProperty(paste,"toolTip",[]{return GAD_TR("Add files copied or cut to the clipboard, using the current destination.");});
    sourceBox->setSizePolicy(QSizePolicy::Maximum,QSizePolicy::Preferred);
    panels->addWidget(sourceBox);
    panels->addWidget(destinationBox, 1);
    // Une seule boîte persistante conserve les contrôles, les connexions et les réglages immédiats.
    auto *settingsBox=I18n::localized(new QGroupBox,"title",[]{return GAD_TR("Settings");});settingsBox->setObjectName("settingsBox");
    auto *settingsRow=new QHBoxLayout(settingsBox);
    auto *settingsButton=I18n::localized(new QToolButton,"text",[]{return GAD_TR("Options…");});settingsButton->setObjectName("settingsButton");
    I18n::bindProperty(settingsButton,"toolTip",[]{return GAD_TR("Configure transfer options, shortcuts, speed limits and completion actions.");});
    settingsButton->setIcon(QIcon::fromTheme("configure",style()->standardIcon(QStyle::SP_FileDialogDetailedView)));settingsButton->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    auto *settingsDialog=I18n::localized(new QDialog(this),"windowTitle",[]{return GAD_TR("Settings");});settingsDialog->setObjectName("settingsDialog");settingsDialog->setWindowModality(Qt::WindowModal);
    auto *dialogLayout=new QVBoxLayout(settingsDialog);dialogLayout->setContentsMargins(16,16,16,16);dialogLayout->setSpacing(12);
    auto *settingsPanel=new QWidget;settingsPanel->setObjectName("settingsPanel");auto *settingsLayout=new QVBoxLayout(settingsPanel);settingsLayout->setSpacing(12);
    auto *settingsScroll=new QScrollArea;settingsScroll->setWidgetResizable(true);settingsScroll->setFrameShape(QFrame::NoFrame);settingsScroll->setWidget(settingsPanel);
    auto *settingsTabs=new QTabWidget;settingsTabs->setObjectName("settingsTabs");settingsTabs->addTab(settingsScroll,QString());
    I18n::onChange(settingsTabs,"tabs",[settingsTabs]{settingsTabs->setTabText(0,GAD_TR("Settings"));if(settingsTabs->count()>1)settingsTabs->setTabText(1,GAD_TR("Shortcuts"));if(settingsTabs->count()>2)settingsTabs->setTabText(2,GAD_TR("Speed limits"));if(settingsTabs->count()>3)settingsTabs->setTabText(3,GAD_TR("Batch completion"));if(settingsTabs->count()>4)settingsTabs->setTabText(4,GAD_TR("Exclusions"));});
    // Les réglages de débit et de fin de lot disposent chacun d’une page défilante.
    auto *ratesPanel=new QWidget;ratesPanel->setObjectName("ratesPanel");auto *ratesLayout=new QVBoxLayout(ratesPanel);ratesLayout->setSpacing(12);
    auto *ratesScroll=new QScrollArea;ratesScroll->setWidgetResizable(true);ratesScroll->setFrameShape(QFrame::NoFrame);ratesScroll->setWidget(ratesPanel);
    auto *completionPanel=new QWidget;completionPanel->setObjectName("completionPanel");auto *completionLayout=new QVBoxLayout(completionPanel);completionLayout->setSpacing(12);
    auto *completionScroll=new QScrollArea;completionScroll->setObjectName("completionScroll");completionScroll->setWidgetResizable(true);completionScroll->setFrameShape(QFrame::NoFrame);completionScroll->setWidget(completionPanel);
    auto *commandUsage=new QLabel("gad --configure [options]");commandUsage->setTextInteractionFlags(Qt::TextSelectableByMouse);dialogLayout->addWidget(commandUsage);
    dialogLayout->addWidget(settingsTabs);
    auto *settingsButtons=new QDialogButtonBox;auto *settingsClose=I18n::localized(new QPushButton(QIcon::fromTheme("window-close",style()->standardIcon(QStyle::SP_DialogCloseButton)),QString()),"text",[]{return GAD_TR("Close");});settingsClose->setObjectName("settingsCloseButton");
    settingsButtons->addButton(settingsClose,QDialogButtonBox::RejectRole);connect(settingsButtons,&QDialogButtonBox::rejected,settingsDialog,&QDialog::reject);dialogLayout->addWidget(settingsButtons);
    settingsDialog->setMinimumSize(800,740);settingsDialog->resize(800,740);
    settingsRow->addWidget(settingsButton);panels->addWidget(settingsBox);layout->addLayout(panels);
    // Les préférences Qt sont transmises au moteur et capturées ensuite dans chaque nouveau lot.
    verifyMd5 = I18n::localized(new QCheckBox(QString()),"text",[=]{return GAD_TR("Verify files using MD5");});
    verifyMd5->setObjectName("verifyMd5");
    I18n::bindProperty(verifyMd5,"toolTip",[=]{return GAD_TR("Reads and compares source and destination contents before marking each file complete.\nApplies to new transfers, including those started from Dolphin.");});
    verifyMd5->setChecked(QSettings().value("verifyMd5", false).toBool());
    // « startup » : un choix déjà mémorisé s’applique même si le journal ne peut pas encore être écrit.
    engine({{"command", Protocol::Command::Configure},{"startup",true}, {"verify_md5", verifyMd5->isChecked()}});
    connect(verifyMd5,&QCheckBox::toggled,this,[this](bool enabled){configureOption(verifyMd5,"verifyMd5","verify_md5",enabled);});
    verifyProperties=I18n::localized(new QCheckBox(QString()),"text",[=]{return GAD_TR("Verify properties");});
    verifyProperties->setObjectName("verifyProperties");
    I18n::bindProperty(verifyProperties,"toolTip",[=]{return GAD_TR("Compares visible owner, group, permissions, ACLs, and extended attributes.\nReports differences or incomplete checks.\nCopies are kept with a warning; a regular move keeps the source if verification fails.\nDoes not replicate these properties.");});
    verifyProperties->setChecked(QSettings().value("verifyProperties",false).toBool());
    engine({{"command",Protocol::Command::Configure},{"startup",true},{"verify_properties",verifyProperties->isChecked()}});
    connect(verifyProperties,&QCheckBox::toggled,this,[this](bool enabled){configureOption(verifyProperties,"verifyProperties","verify_properties",enabled);});
    verifySpace=I18n::localized(new QCheckBox(QString()),"text",[=]{return GAD_TR("Check available space");});
    verifySpace->setObjectName("verifySpace");
    I18n::bindProperty(verifySpace,"toolTip",[=]{return GAD_TR("Before each batch, estimates the space needed for queued files on each volume.\nPrevious destinations remain accounted for so they can be restored.\nPrevents starting if space is insufficient.\nIf space cannot be checked, displays a warning and continues.\nExisting batches keep their settings.");});
    verifySpace->setChecked(QSettings().value("verifySpace",false).toBool());
    engine({{"command",Protocol::Command::Configure},{"startup",true},{"verify_space",verifySpace->isChecked()}});
    connect(verifySpace,&QCheckBox::toggled,this,[this](bool enabled){configureOption(verifySpace,"verifySpace","verify_space",enabled);});
    keepHistory = I18n::localized(new QCheckBox(QString()),"text",[=]{return GAD_TR("Keep history");});
    keepHistory->setObjectName("keepHistory");
    I18n::bindProperty(keepHistory,"toolTip",[=]{return GAD_TR("Keeps operations between sessions.\nReplaced files are retained for restoration; clearing history removes this possibility.");});
    keepHistory->setChecked(QSettings().value("keepHistory", true).toBool());
    engine({{"command", Protocol::Command::Configure},{"startup",true}, {"keep_history", keepHistory->isChecked()}});
    connect(keepHistory,&QCheckBox::toggled,this,[this](bool enabled){configureOption(keepHistory,"keepHistory","keep_history",enabled);});
    // Les anciens journaux sans point compatible restent dans le parcours de remise en état.
    resumeInterrupted=I18n::localized(new QCheckBox(QString()),"text",[=]{return GAD_TR("Resume after interruption");});
    resumeInterrupted->setObjectName("resumeInterrupted");
    I18n::bindProperty(resumeInterrupted,"toolTip",[=]{return GAD_TR("Creates durable checkpoints and resumes new batches after a crash or restart.\nDeliberately canceled operations are never restarted.\nExisting batches keep their settings.");});
    resumeInterrupted->setChecked(QSettings().value("resumeInterrupted",true).toBool());
    engine({{"command",Protocol::Command::Configure},{"startup",true},{"resume_interrupted",resumeInterrupted->isChecked()}});
    connect(resumeInterrupted,&QCheckBox::toggled,this,[this](bool enabled){configureOption(resumeInterrupted,"resumeInterrupted","resume_interrupted",enabled);});
    // Le démarrage de session reste facultatif et se fait dans la zone de notification.
    auto *startup = I18n::localized(new QCheckBox(QString()),"text",[=]{return GAD_TR("Launch at startup");});
    startup->setObjectName("launchAtStartup");
    I18n::bindProperty(startup,"toolTip",[=]{return GAD_TR("Starts Gad in the system tray when you sign in.");});
    startup->setChecked(autostartEnabled());
    connect(startup,&QCheckBox::toggled,this,[this,startup](bool enabled) {
        if(!setAutostart(enabled)) {
            QSignalBlocker blocker(startup);startup->setChecked(autostartEnabled());
            error(GAD_TR("Unable to change Gad's startup setting."));
        }
    });
    // Les noms CLI restent littéraux dans toutes les langues, sous la case correspondante.
    const auto commandHint=[](const QString &name,const QString &command) {
        auto *hint=new QLabel(command);hint->setObjectName(name+"CommandOption");
        auto palette=hint->palette();palette.setColor(QPalette::WindowText,palette.color(QPalette::Disabled,QPalette::WindowText));hint->setPalette(palette);
        hint->setWordWrap(true);hint->setFont(QFontDatabase::systemFont(QFontDatabase::FixedFont));hint->setTextFormat(Qt::PlainText);hint->setTextInteractionFlags(Qt::TextSelectableByMouse);
        return hint;
    };
    const auto commandOption=[commandHint](QCheckBox *check,const QString &command) {
        auto *container=new QWidget;auto *column=new QVBoxLayout(container);column->setContentsMargins(0,0,0,0);column->setSpacing(2);
        column->addWidget(check);auto *hint=commandHint(check->objectName(),command);
        hint->setContentsMargins(check->style()->pixelMetric(QStyle::PM_IndicatorWidth)+check->style()->pixelMetric(QStyle::PM_CheckBoxLabelSpacing),0,0,4);
        column->addWidget(hint);return container;
    };
    auto *checks=new QGridLayout;checks->addWidget(commandOption(verifyMd5,"--md5 / --no-md5"),0,0);checks->addWidget(commandOption(verifyProperties,"--properties / --no-properties"),0,1);checks->addWidget(commandOption(verifySpace,"--verify-space / --no-verify-space"),1,0);checks->addWidget(commandOption(keepHistory,"--keep-history / --no-keep-history"),1,1);checks->addWidget(commandOption(startup,"--autostart / --no-autostart"),2,0);checks->addWidget(commandOption(resumeInterrupted,"--resume-interrupted / --no-resume-interrupted"),4,0,1,2);settingsLayout->addLayout(checks);
    verifyFastMove=I18n::localized(new QCheckBox,"text",[]{return GAD_TR("Verify fast moves");});verifyFastMove->setObjectName("verifyFastMove");
    I18n::bindProperty(verifyFastMove,"toolTip",[]{return GAD_TR("After a local rename, checks identity, type, size, modification time, permissions, owner/group, symbolic links, the complete tree and removal of the original path.\nDoes not read file contents; MD5 remains a separate option that uses the copy path.\nA failed check keeps the moved result and its restoration journal.\nApplies to new requests and is saved in profiles.");});
    verifyFastMove->setChecked(QSettings().value("verifyFastMove",false).toBool());checks->addWidget(commandOption(verifyFastMove,"--verify-fast-move / --no-verify-fast-move"),5,0,1,2);
    progressMessage=I18n::localized(new QCheckBox,"text",[]{return GAD_TR("Show transfer progress in KDE");});progressMessage->setObjectName("progressMessage");
    I18n::bindProperty(progressMessage,"toolTip",[]{return GAD_TR("Shows the KDE progress message, including when Gad is hidden.\nDisabling it hides the message without pausing or canceling transfers.");});
    progressMessage->setChecked(QSettings().value("progressMessage",true).toBool());checks->addWidget(commandOption(progressMessage,"--progress-message / --no-progress-message"),6,0,1,2);
    connect(progressMessage,&QCheckBox::toggled,this,[this](bool visible){handle({{"command",Protocol::Command::Configure},{"gui_settings",QJsonObject{{"progressMessage",visible}}}});});

    engine({{"command",Protocol::Command::Configure},{"startup",true},{"verify_fast_move",verifyFastMove->isChecked()}});
    connect(verifyFastMove,&QCheckBox::toggled,this,[this](bool enabled){const auto result=handle({{"command",Protocol::Command::Configure},{"verify_fast_move",enabled}});if(result.contains("error")){QSignalBlocker blocker(verifyFastMove);verifyFastMove->setChecked(!enabled);error(result["error"].toString());}});
    // Les préférences de sélection sont figées dans chaque requête, avant une éventuelle résolution KIO.
    exclusionRules={{"include_hidden",QSettings().value("includeHidden",true).toBool()},
        {"directories",QJsonArray::fromStringList(QSettings().value("excludeDirectories").toStringList())},
        {"files",QJsonArray::fromStringList(QSettings().value("excludeFiles").toStringList())}};
    auto *selectionOptions=new QVBoxLayout;
    includeHidden=I18n::localized(new QCheckBox, "text",[]{return GAD_TR("Include hidden items");});includeHidden->setObjectName("includeHidden");
    I18n::bindProperty(includeHidden,"toolTip",[]{return GAD_TR("Hidden items have a name starting with a dot.\nThis option applies to new copies and moves only.");});
    includeHidden->setChecked(exclusionRules["include_hidden"].toBool());checks->addWidget(commandOption(includeHidden,"--include-hidden / --no-include-hidden"),2,1);
    allowDuplication=I18n::localized(new QCheckBox,"text",[]{return GAD_TR("Allow duplication in the same folder");});allowDuplication->setObjectName("allowDuplication");
    I18n::bindProperty(allowDuplication,"toolTip",[]{return GAD_TR("Copying into the source folder creates name_copied1, name_copied2, etc.\nFile extensions are preserved.\nApplies to new copies only; moves are not duplicated.");});
    allowDuplication->setChecked(QSettings().value("allowDuplication",false).toBool());checks->addWidget(commandOption(allowDuplication,"--allow-duplication / --no-allow-duplication"),3,0,1,2);
    engine({{"command",Protocol::Command::Configure},{"startup",true},{"allow_duplication",allowDuplication->isChecked()}});
    connect(allowDuplication,&QCheckBox::toggled,this,[this](bool enabled){
        const auto result=handle({{"command",Protocol::Command::Configure},{"allow_duplication",enabled}});
        if(result.contains("error")){QSignalBlocker blocker(allowDuplication);allowDuplication->setChecked(!enabled);error(result["error"].toString());}
    });
    // Capturer cette politique pour les nouvelles demandes uniquement ; les lots en attente gardent leur choix.
    conflictPolicy=new QComboBox;conflictPolicy->setObjectName("conflictPolicy");
    for(const auto &value:QStringList{"ask","skip","newer","rename"})conflictPolicy->addItem(value,value);
    I18n::onChange(conflictPolicy,"labels",[this]{QSignalBlocker blocker(conflictPolicy);conflictPolicy->setItemText(0,GAD_TR("Ask"));conflictPolicy->setItemText(1,GAD_TR("Skip existing files"));conflictPolicy->setItemText(2,GAD_TR("Replace older files only"));conflictPolicy->setItemText(3,GAD_TR("Keep both files"));});
    auto *conflictLabel=I18n::localized(new QLabel,"text",[]{return GAD_TR("File conflicts:");});selectionOptions->addWidget(conflictLabel);selectionOptions->addWidget(conflictPolicy);
    selectionOptions->addWidget(commandHint("conflictPolicy","--conflict-policy ask|skip|newer|rename"));
    I18n::bindProperty(conflictPolicy,"toolTip",[]{return GAD_TR("Applies to new requests and is saved in profiles.\nExisting folders are merged.\nOlder means a strictly earlier modification time; equal or newer files are kept.\nUnreadable dates or symbolic links stop the file instead of replacing it automatically.");});
    conflictPolicy->setCurrentIndex(qMax(0,conflictPolicy->findData(QSettings().value("conflictPolicy","ask"))));
    engine({{"command",Protocol::Command::Configure},{"startup",true},{"conflict_policy",conflictPolicy->currentData().toString()}});
    connect(conflictPolicy,qOverload<int>(&QComboBox::currentIndexChanged),this,[this]{const auto result=handle({{"command",Protocol::Command::Configure},{"conflict_policy",conflictPolicy->currentData().toString()}});if(result.contains("error")){QSignalBlocker blocker(conflictPolicy);conflictPolicy->setCurrentIndex(qMax(0,conflictPolicy->findData(QSettings().value("conflictPolicy","ask"))));error(result["error"].toString());}});
    exclusionSummary=new QLabel;exclusionSummary->setObjectName("exclusionSummary");exclusionSummary->setTextFormat(Qt::PlainText);settingsLayout->addLayout(selectionOptions);
    I18n::onChange(exclusionSummary,"rules",[this]{updateExclusionSummary();});
    const auto exclusionsConfigured=engine({{"command",Protocol::Command::Configure},{"startup",true},{"exclusions",exclusionRules}});
    if(exclusionsConfigured.contains("error")){const auto message=exclusionsConfigured["error"].toString();QTimer::singleShot(0,this,[this,message]{error(message);});}
    connect(includeHidden,&QCheckBox::toggled,this,[this](bool enabled){
        auto rules=exclusionRules;rules["include_hidden"]=enabled;
        const auto result=handle({{"command",Protocol::Command::Configure},{"exclusions",rules}});
        if(result.contains("error")){QSignalBlocker blocker(includeHidden);includeHidden->setChecked(exclusionRules["include_hidden"].toBool(true));error(result["error"].toString());}
    });
    auto *options = new QHBoxLayout;
    // Le plafond global s’applique immédiatement à la somme des transferts, même déjà démarrés.
    globalRate=new SpeedLimitSpinBox;globalRate->setObjectName("globalRateLimit");
    globalRate->setSingleStep(1);
    I18n::bindProperty(globalRate,"suffix",[=]{return GAD_TR(" MiB/s");});I18n::bindProperty(globalRate,"specialValueText",[=]{return GAD_TR("Unlimited");});globalRate->setKeyboardTracking(false);
    I18n::bindProperty(globalRate,"toolTip",[=]{return GAD_TR("Total speed limit for copies and moves that copy data.\n0 = unlimited.\nCan be changed during transfers; fast renames are not throttled.");});
    globalRate->setValue(QSettings().value("rateLimit",0).toLongLong()/1048576.0);
    engine({{"command",Protocol::Command::Configure},{"startup",true},{"rate_limit",qRound64(globalRate->value()*1048576)}});
    connect(globalRate,&QDoubleSpinBox::valueChanged,this,[this](double value){
        const auto bytes=qRound64(value*1048576);
        const auto result=engine({{"command",Protocol::Command::Configure},{"rate_limit",bytes}});
        if(result.contains("error"))error(result["error"].toString());
        else QSettings().setValue("rateLimit",bytes);
        refresh();
    });
    auto *rateLabel=I18n::localized(new QLabel(QString()),"text",[=]{return GAD_TR("Global speed limit:");});rateLabel->setBuddy(globalRate);
    options->addWidget(rateLabel);options->addWidget(globalRate);
    ratesLayout->addLayout(options);
    ratesLayout->addWidget(commandHint("globalRate","--rate-limit MiB/s"));
    // Le plafond par défaut est capturé à la soumission, distinct de la limite globale active.
    requestRate=new SpeedLimitSpinBox;requestRate->setObjectName("defaultRequestRateLimit");requestRate->setKeyboardTracking(false);
    I18n::bindProperty(requestRate,"suffix",[]{return GAD_TR(" MiB/s");});I18n::bindProperty(requestRate,"specialValueText",[]{return GAD_TR("Unlimited");});
    I18n::bindProperty(requestRate,"toolTip",[]{return GAD_TR("Applies to new requests only.\nExisting requests and the global speed limit stay unchanged.");});
    requestRate->setValue(QSettings().value("requestRateLimit",0).toLongLong()/1048576.0);
    connect(requestRate,&QDoubleSpinBox::valueChanged,this,[](double value){QSettings().setValue("requestRateLimit",qRound64(value*1048576));});
    auto *requestRateRow=new QHBoxLayout;auto *requestRateLabel=I18n::localized(new QLabel,"text",[]{return GAD_TR("Default limit for new requests:");});requestRateLabel->setBuddy(requestRate);requestRateRow->addWidget(requestRateLabel);requestRateRow->addWidget(requestRate);ratesLayout->addLayout(requestRateRow);
    ratesLayout->addWidget(commandHint("requestRate","--request-rate-limit MiB/s"));
    // Les demandes actives ont leur propre débit et estimation, sans ajouter de niveaux à l’arbre.
    requestMetrics=new QLabel;requestMetrics->setObjectName("requestMetrics");requestMetrics->setTextFormat(Qt::PlainText);
    requestMetrics->setWordWrap(true);requestMetrics->setTextInteractionFlags(Qt::TextSelectableByMouse);
    I18n::bindProperty(requestMetrics,"toolTip",[=]{return GAD_TR("Speeds measured over the last five seconds of activity.\nRemaining time covers the whole request; if MD5 speed is unknown, only copy time is estimated.\nTimes are approximate.");});
    requestMetrics->hide();metricsClock.start();
    summary = I18n::localized(new QLabel(QString()),"text",[=]{return GAD_TR("Ready to copy");});
    summary->setAlignment(Qt::AlignRight | Qt::AlignVCenter);
    summary->setWordWrap(true);
    summary->setTextFormat(Qt::PlainText);
    progress = new QProgressBar; progress->setRange(0, 1000); progress->setValue(0); progress->setTextVisible(false); progress->setMaximumHeight(8); layout->addWidget(progress);
    auto *controls = new QHBoxLayout;
    controls->addStretch();
    pause = I18n::localized(new QPushButton(QIcon::fromTheme("media-playback-pause"),QString()),"text",[=]{return GAD_TR("Pause all");});
    pause->setObjectName("queueControlButton");
    I18n::bindProperty(pause,"toolTip",[]{return GAD_TR("Starts the prepared queue, pauses active transfers, or resumes the paused queue.");});
    connect(pause, &QPushButton::clicked, this, [this] {
        const bool isPaused=state["paused"].toBool();bool active=false;
        for(const auto &value:state["jobs"].toArray()){const auto job=value.toObject();active|=!job["start_required"].toBool() && !finished(job["state"].toString()) && !job["cancel"].toBool();}
        handle({{"command",Protocol::Command::Pause},{"paused",active && !isPaused}});
    });
    controls->addWidget(pause);
    // Le menu sépare les commandes globales des actions limitées aux lignes sélectionnées.
    auto *cancel = I18n::localized(new QPushButton(QIcon::fromTheme("process-stop"),QString()),"text",[=]{return GAD_TR("Cancellation");});
    cancel->setObjectName("cancellationMenu");
    auto *cancelMenu = new QMenu(cancel); cancelMenu->setToolTipsVisible(true);
    auto *cancelAll = I18n::localized(cancelMenu->addAction(QString()),"text",[=]{return GAD_TR("Cancel all");}); cancelAll->setIcon(QIcon::fromTheme("process-stop",style()->standardIcon(QStyle::SP_BrowserStop)));
    cancelAll->setObjectName("cancelAllAction");
    I18n::bindProperty(cancelAll,"toolTip",[=]{return GAD_TR("Stops active and queued copies and moves, keeping files already transferred.");});
    connect(cancelAll, &QAction::triggered, this, [this] {
        const auto result=handle({{"command",Protocol::Command::CancelAll}});
        if(result.contains("error"))error(result["error"].toString());
        refresh();
    });
    auto *undoAll = I18n::localized(cancelMenu->addAction(QString()),"text",[=]{return GAD_TR("Cancel all and restore");}); undoAll->setIcon(QIcon::fromTheme("edit-undo",style()->standardIcon(QStyle::SP_ArrowBack)));
    undoAll->setObjectName("undoAllAction");
    I18n::bindProperty(undoAll,"toolTip",[=]{return GAD_TR("Stops all operations and restores copies, moves, and replacements still in history, from newest to oldest.");});
    connect(undoAll, &QAction::triggered, this, [this] {
        const auto result=handle({{"command",Protocol::Command::UndoAll}});
        if(result.contains("error"))error(result["error"].toString());
        else if(result["skipped_legacy"].toInt()>0) QMessageBox::information(this,"Gad",QString(GAD_TR("%1 older operation(s) have no journal and cannot be restored. Other operations will be restored.")).arg(result["skipped_legacy"].toInt()));
        refresh();
    });
    cancelMenu->addSeparator();
    auto *cancelSelected = I18n::localized(cancelMenu->addAction(QString()),"text",[=]{return GAD_TR("Cancel selected operations");}); cancelSelected->setIcon(QIcon::fromTheme("process-stop",style()->standardIcon(QStyle::SP_BrowserStop)));
    auto *undoSelected = I18n::localized(cancelMenu->addAction(QString()),"text",[=]{return GAD_TR("Cancel, delete, and move back");}); undoSelected->setIcon(QIcon::fromTheme("edit-undo",style()->standardIcon(QStyle::SP_ArrowBack)));
    I18n::bindProperty(undoSelected,"toolTip",[=]{return GAD_TR("Stops selected operations, deletes their copies, and moves files back to their source.\nAlso restores replaced files.\nFiles changed since the transfer are kept with an explicit error.");});
    I18n::bindProperty(cancel,"toolTip",[=]{return GAD_TR("Menu commands apply to operations.\nDelete handles each selected row according to its state.\nBackspace also restores completed rows.");});
    cancel->setMenu(cancelMenu); controls->addWidget(cancel);
    connect(cancelSelected, &QAction::triggered, this, [this] { cancelSelection(false); });
    connect(undoSelected, &QAction::triggered, this, [this] { cancelSelection(true); });
    auto *clear = I18n::localized(new QPushButton(QIcon::fromTheme("edit-clear-history", QIcon::fromTheme("edit-clear", style()->standardIcon(QStyle::SP_DialogResetButton))),QString()),"text",[=]{return GAD_TR("Clear completed operations");});
    clear->setObjectName("clearHistoryButton");
    I18n::bindProperty(clear,"toolTip",[=]{return GAD_TR("Clears completed operations and the backups needed to restore them.");}); controls->addWidget(clear);
    connect(clear, &QPushButton::clicked, this, [this] { auto result=engine({{"command", Protocol::Command::Clear}}); if(result.contains("error")) error(result["error"].toString()); refresh(); });
    layout->addLayout(controls);
    // Les items sont conservés entre deux rafraîchissements afin de ne pas perdre survol et sélection.
    auto *transferTree=new TransferTree;tree=transferTree;
    transferTree->reorder=[this](QJsonObject request){
        request["command"]=Protocol::Command::ReorderRows;
        const auto result=engine(request);if(result.contains("error"))error(result["error"].toString());refresh();
    };
    transferTree->presentationChanged=[this]{refresh();};
    tree->setItemDelegate(new RequestDelegate(tree));
    tree->setHeaderLabels({GAD_TR("Source"), GAD_TR("Destination"), GAD_TR("Status"), GAD_TR("Progress"), GAD_TR("Details"), GAD_TR("Order")});
    // La nouvelle colonne est visuellement première ; Source conserve les branches de l’arbre.
    tree->setTreePosition(0);tree->header()->moveSection(tree->header()->visualIndex(TableView::OrderColumn),0);
    transferTree->updateHeaderIndicators();
    I18n::bindProperty(tree,"whatsThis",[=]{return GAD_TR("Delete: removes completed rows, cancels active rows, and removes queued rows. Backspace: restores selected completed copies and moves; otherwise acts like Delete. Two operations can run together on separate disks. Right-click: Process next and Reorder queue change the order of queued batches.");});
    tree->setAlternatingRowColors(false); tree->setUniformRowHeights(true);
    tree->setSelectionMode(QAbstractItemView::ExtendedSelection);
    // Le clic droit réutilise exactement le protocole des boutons et des raccourcis.
    rowMenu = new QMenu(tree); rowMenu->setObjectName("rowContextMenu");
    rowOpenFolder=I18n::localized(rowMenu->addAction(QIcon::fromTheme("folder-open"),QString()),"text",[=]{return GAD_TR("Open containing folder");});rowOpenFolder->setObjectName("rowOpenFolder");
    rowLaunchFile=I18n::localized(rowMenu->addAction(QIcon::fromTheme("document-open"),QString()),"text",[=]{return GAD_TR("Open file");});rowLaunchFile->setObjectName("rowLaunchFile");
    rowOpenFolder->setEnabled(false);rowLaunchFile->setEnabled(false);
    connect(rowOpenFolder,&QAction::triggered,this,&Window::openSelectedFolders);
    connect(rowLaunchFile,&QAction::triggered,this,&Window::launchSelectedFile);
    rowMenu->addSeparator();
    rowSelectRequest=I18n::localized(rowMenu->addAction(QString()),"text",[=]{return GAD_TR("Select entire batch");});rowSelectRequest->setObjectName("rowSelectRequest"); rowSelectRequest->setIcon(QIcon::fromTheme("edit-select-all",style()->standardIcon(QStyle::SP_DialogApplyButton)));
    connect(rowSelectRequest,&QAction::triggered,this,[this]{
        QSet<qint64> ids;for(auto *item:tree->selectedItems())ids.insert(item->data(0,Qt::UserRole).toLongLong());
        for(const auto id:ids) {
            const auto rows=entryRows.value(id);
            if(rows.isEmpty()){auto *placeholder=jobRows.value(id);if(placeholder && !placeholder->isHidden())placeholder->setSelected(true);}
            else for(auto *row:rows)if(!row->isHidden())row->setSelected(true);
        }
    });
    rowNext=I18n::localized(rowMenu->addAction(QIcon::fromTheme("go-top"),QString()),"text",[=]{return GAD_TR("Process next");});rowNext->setObjectName("rowNext");
    auto *priorityMenu=I18n::localized(rowMenu->addMenu(QString()),"title",[=]{return GAD_TR("Reorder queue");});
    rowUp=I18n::localized(priorityMenu->addAction(QIcon::fromTheme("go-up"),QString()),"text",[=]{return GAD_TR("Move up");});rowUp->setObjectName("rowUp");
    rowDown=I18n::localized(priorityMenu->addAction(QIcon::fromTheme("go-down"),QString()),"text",[=]{return GAD_TR("Move down");});rowDown->setObjectName("rowDown");
    rowLast=I18n::localized(priorityMenu->addAction(QIcon::fromTheme("go-bottom"),QString()),"text",[=]{return GAD_TR("Move to end of queue");});rowLast->setObjectName("rowLast");
    for(auto *action:{rowNext,rowUp,rowDown,rowLast})I18n::bindProperty(action,"toolTip",[=]{return GAD_TR("Changes the priority of queued rows.\nFolders keep their descendants; destinations and active transfers are unchanged.");});
    connect(rowNext,&QAction::triggered,this,[this]{reorderSelection("next");});
    priorityMenu->setIcon(QIcon::fromTheme("view-sort",style()->standardIcon(QStyle::SP_ArrowUp)));
    connect(rowUp,&QAction::triggered,this,[this]{reorderSelection("up");});
    connect(rowDown,&QAction::triggered,this,[this]{reorderSelection("down");});
    connect(rowLast,&QAction::triggered,this,[this]{reorderSelection("last");});
    rowMenu->addSeparator();
    rowCancel = I18n::localized(rowMenu->addAction(QIcon::fromTheme("process-stop"),QString()),"text",[=]{return GAD_TR("Cancel and keep completed files");}); rowCancel->setObjectName("rowCancel");
    rowUndo = I18n::localized(rowMenu->addAction(QIcon::fromTheme("edit-undo"),QString()),"text",[=]{return GAD_TR("Cancel and restore");}); rowUndo->setObjectName("rowUndo");
    rowMenu->addSeparator();
    rowRate=I18n::localized(rowMenu->addAction(QIcon::fromTheme("speedometer"),QString()),"text",[=]{return GAD_TR("Limit request speed…");});
    rowRate->setObjectName("rowRateLimit");
    I18n::bindProperty(rowRate,"toolTip",[=]{return GAD_TR("Applies a limit to all rows in the selected requests.\nThe global limit still applies.");});
    connect(rowRate,&QAction::triggered,this,&Window::showRateLimit);
    rowPause = I18n::localized(rowMenu->addAction(QIcon::fromTheme("media-playback-pause"),QString()),"text",[=]{return GAD_TR("Pause");}); rowPause->setObjectName("rowPause");
    rowResume = I18n::localized(rowMenu->addAction(QIcon::fromTheme("media-playback-start"),QString()),"text",[=]{return GAD_TR("Resume");}); rowResume->setObjectName("rowResume");
    rowRetry = I18n::localized(rowMenu->addAction(QIcon::fromTheme("view-refresh"),QString()),"text",[=]{return GAD_TR("Reactivate canceled rows");}); rowRetry->setObjectName("rowRetry");
    rowRetryErrors=I18n::localized(rowMenu->addAction(QIcon::fromTheme("view-refresh"),QString()),"text",[=]{return GAD_TR("Retry failed files only");});rowRetryErrors->setObjectName("rowRetryErrors"); rowRetryErrors->setIcon(QIcon::fromTheme("view-refresh",style()->standardIcon(QStyle::SP_BrowserReload)));
    connect(rowRetryErrors,&QAction::triggered,this,&Window::retryErrorSelection);
    rowRecover=I18n::localized(rowMenu->addAction(QIcon::fromTheme("media-playback-start"),QString()),"text",[=]{return GAD_TR("Resume interrupted batches");});
    rowRecover->setObjectName("rowRecover");
    I18n::bindProperty(rowRecover,"toolTip",[=]{return GAD_TR("Verifies and resumes interrupted batches containing the selected rows, without copying completed files again.");});
    connect(rowRecover,&QAction::triggered,this,[this]{
        QSet<qint64> selected;
        for(auto *item:tree->selectedItems()) {
            const auto *owner=RowTree::owner(item);
            if(owner->data(0,Qt::UserRole+6).toBool())selected.insert(owner->data(0,Qt::UserRole).toLongLong());
        }
        if(selected.isEmpty())return;
        QJsonArray ids;for(const auto id:selected)ids.append(id);
        const auto result=handle({{"command",Protocol::Command::ResumeInterrupted},{"ids",ids}});
        if(result.contains("error"))error(result["error"].toString());
        refresh();
    });
    rowMenu->addSeparator();
    rowRemove = I18n::localized(rowMenu->addAction(QIcon::fromTheme("edit-delete"),QString()),"text",[=]{return GAD_TR("Remove from list / stop");}); rowRemove->setObjectName("rowRemove");
    connect(rowCancel,&QAction::triggered,this,[this]{performSelection("cancel_selection");});
    connect(rowUndo,&QAction::triggered,this,[this]{performSelection("undo_selection");});
    connect(rowPause,&QAction::triggered,this,[this]{performSelection("pause_selection",{{"paused",true}});});
    connect(rowResume,&QAction::triggered,this,[this]{performSelection("pause_selection",{{"paused",false}});});
    connect(rowRetry,&QAction::triggered,this,[this]{performSelection("retry_selection");});
    connect(rowRemove,&QAction::triggered,this,[this]{deleteSelection();});
    tree->setContextMenuPolicy(Qt::CustomContextMenu);
    connect(tree,&QTreeWidget::customContextMenuRequested,this,[this](const QPoint &point){
        auto *item=tree->itemAt(point); if(!item)return;
        if(!item->isSelected()){tree->clearSelection();tree->setCurrentItem(item);item->setSelected(true);}
        updateRowActions(); rowMenu->popup(tree->viewport()->mapToGlobal(point));
    });

    connect(tree, &QTreeWidget::itemSelectionChanged, cancel, [this,cancelSelected,undoSelected] {
        const bool selected=!tree->selectedItems().isEmpty();
        cancelSelected->setEnabled(selected);undoSelected->setEnabled(selected);
        updateRowActions();
    });
    cancelSelected->setEnabled(false);undoSelected->setEnabled(false);
    auto *remove = new QShortcut(QKeySequence(Qt::Key_Delete), tree);
    remove->setContext(Qt::WidgetWithChildrenShortcut);
    remove->setAutoRepeat(false);
    connect(remove, &QShortcut::activated, this, [this] { deleteSelection(); });
    auto *restore = new QShortcut(QKeySequence(Qt::Key_Backspace), tree);
    restore->setContext(Qt::WidgetWithChildrenShortcut);
    restore->setAutoRepeat(false);
    connect(restore, &QShortcut::activated, this, [this] { deleteSelection(true); });
    tree->header()->setSectionResizeMode(QHeaderView::Interactive);
    // Qt garde seulement la largeur nécessaire au titre, à la flèche et aux numéros.
    tree->header()->setSectionResizeMode(TableView::OrderColumn,QHeaderView::ResizeToContents);
    tree->setColumnWidth(0, 285); tree->setColumnWidth(1, 295); tree->setColumnWidth(2, 100); tree->setColumnWidth(3, 150);
    tree->header()->setStretchLastSection(true);
    setupHistorySearch(layout,controls);
    layout->addWidget(tree, 1);
    layout->addWidget(requestMetrics);
    // Les confirmations de conflit restent sous les fichiers, avant le récapitulatif et le pied de fenêtre.
    conflictBox = new QFrame;
    conflictBox->setObjectName("conflictPanel");
    conflictBox->setStyleSheet("QFrame#conflictPanel { border: 1px solid palette(mid); border-left: 4px solid palette(highlight); border-radius: 6px; }");
    auto *conflicts = new QVBoxLayout(conflictBox);
    auto *heading = new QHBoxLayout;
    auto *warning = new QLabel; warning->setPixmap(QIcon::fromTheme("dialog-warning", style()->standardIcon(QStyle::SP_MessageBoxWarning)).pixmap(24,24));
    heading->addWidget(warning);
    conflictTitle = new QLabel; conflictTitle->setTextFormat(Qt::PlainText); conflictTitle->setWordWrap(true);
    auto titleFont=conflictTitle->font(); titleFont.setBold(true); titleFont.setPointSize(titleFont.pointSize()+1); conflictTitle->setFont(titleFont);
    heading->addWidget(conflictTitle,1);
    auto *locate = I18n::localized(new QPushButton(QIcon::fromTheme("edit-find"),QString()),"text",[=]{return GAD_TR("Show file in list");});
    locate->setObjectName("locateConflict");
    I18n::bindProperty(locate,"toolTip",[]{return GAD_TR("Select the file awaiting conflict resolution in the list.");});
    connect(locate,&QPushButton::clicked,this,[this] {
        const auto id=conflictJob; const int index=conflictIndex;
        // La recherche d’historique pourrait masquer la cible malgré les filtres de colonnes vidés.
        findChild<QPushButton *>("historySearchButton")->setChecked(false);
        // Changer le filtre peut rafraîchir l’état : retrouver l’item ensuite, par son identifiant stable.
        static_cast<TransferTree *>(tree)->clearHeaderFilters();
        auto *row=entryRow(id,index);if(!row)return;
        for(auto *ancestor=row->parent();ancestor;ancestor=ancestor->parent())ancestor->setExpanded(true);
        tree->clearSelection();tree->setCurrentItem(row);tree->scrollToItem(row);
    });
    heading->addWidget(locate); conflicts->addLayout(heading);
    conflictSelector = new QComboBox; conflictSelector->setObjectName("conflictSelector");
    connect(conflictSelector,&QComboBox::currentIndexChanged,this,[this]{displayConflict();});
    conflicts->addWidget(conflictSelector);
    auto *comparison = new QHBoxLayout;
    conflictSource=makeConflictFilePanel([]{return GAD_TR("File to copy");},"conflictSource");
    conflictDestination=makeConflictFilePanel([]{return GAD_TR("Already at destination");},"conflictDestination");
    comparison->addWidget(conflictSource.box,1); comparison->addWidget(conflictDestination.box,1); conflicts->addLayout(comparison);
    all = new QCheckBox; all->setObjectName("applyToBatchConflicts"); conflicts->addWidget(all);
    auto *choices = new QHBoxLayout; choices->addStretch();
    for (const auto &choice : QList<QPair<std::function<QString()>, QString>>{{[]{return GAD_TR("Keep existing file");}, "skip"}, {[]{return GAD_TR("Keep both");}, "rename"}, {[]{return GAD_TR("Replace existing file");}, "replace"}}) {
        auto *button = I18n::localized(new QPushButton(QIcon::fromTheme(choice.second=="skip"?"media-skip-forward":choice.second=="rename"?"edit-rename":"document-save"),QString()),"text",choice.first);
        button->setObjectName("resolveConflict_"+choice.second); button->setAutoDefault(false);
        I18n::bindProperty(button,"toolTip",[=]{return choice.second=="skip"?GAD_TR("Skips this file and keeps its source, including during moves."):choice.second=="rename"?GAD_TR("Creates a copy using an available name, such as “file (1).ext”."):GAD_TR("Replaces the destination with the source.\nThe previous destination is retained in the restoration journal.");});
        choices->addWidget(button);
        connect(button, &QPushButton::clicked, this, [this, choice] {
            // L’indice permet au moteur de refuser une réponse devenue périmée avant ce clic.
            const auto result=engine({{"command", Protocol::Command::Resolve}, {"id", conflictJob}, {"index",conflictIndex}, {"action", choice.second}, {"all", all->isChecked()}});
            if(result.contains("error"))error(result["error"].toString());
            refresh();
        });
    }
    conflicts->addLayout(choices); layout->insertWidget(layout->indexOf(tree)+1,conflictBox); conflictBox->hide();
    auto *footer = new QHBoxLayout;
    auto *about = I18n::localized(new QPushButton(QIcon::fromTheme("help-about", style()->standardIcon(QStyle::SP_MessageBoxInformation)),QString()),"text",[=]{return GAD_TR("About");});
    about->setObjectName("aboutButton");
    I18n::bindProperty(about,"toolTip",[]{return GAD_TR("Show the version, license and documentation.");});
    connect(about, &QPushButton::clicked, this, [this] { showAbout(); });
    auto *errorReport=I18n::localized(new QPushButton(QIcon::fromTheme("dialog-warning"),QString()),"text",[=]{return GAD_TR("Error report…");});errorReport->setObjectName("errorReportButton");
    I18n::bindProperty(errorReport,"toolTip",[]{return GAD_TR("View transfer errors, retry failed files or export the report.");});
    connect(errorReport,&QPushButton::clicked,this,&Window::showErrorReport);
    // Le choix est indépendant des widgets des options : profils, CLI et menu partagent cet état.
    const auto savedLanguage=QSettings().value("language","system").toString();
    languageChoice=savedLanguage=="system"?savedLanguage:I18n::resolve(savedLanguage);
    setupCompletion(completionLayout,controls,settingsDialog);
    connect(settingsButton,&QToolButton::clicked,this,[settingsDialog]{settingsDialog->show();settingsDialog->raise();settingsDialog->activateWindow();});
    auto *shortcuts=new QWidget;shortcuts->setObjectName("shortcutsPanel");auto *shortcutOptions=new QVBoxLayout(shortcuts);shortcutOptions->setContentsMargins(16,16,16,16);shortcutOptions->setSpacing(12);settingsTabs->addTab(shortcuts,GAD_TR("Shortcuts"));
    auto *dolphinShortcut=I18n::localized(new QCheckBox,"text",[]{return GAD_TR("Ctrl+V with Gad in Dolphin");});dolphinShortcut->setObjectName("dolphinShortcut");shortcutOptions->addWidget(commandOption(dolphinShortcut,"--dolphin-ctrl-v / --no-dolphin-ctrl-v"));
    const auto helper=dolphinIntegration();dolphinShortcut->setEnabled(!helper.isEmpty());
    QFile receipt(QStandardPaths::writableLocation(QStandardPaths::GenericDataLocation)+"/gad/dolphin-paste.json");
    if(receipt.open(QIODevice::ReadOnly))dolphinShortcut->setChecked(!QJsonDocument::fromJson(receipt.readAll()).object()["files"].toObject().isEmpty());
    auto *shortcutNotice=I18n::localized(new QLabel,"text",[]{return GAD_TR("Restart Dolphin after changing its shortcut.");});shortcutNotice->setWordWrap(true);shortcutOptions->addWidget(shortcutNotice);
    connect(dolphinShortcut,&QCheckBox::toggled,this,[this,dolphinShortcut](bool enabled){
        {QSignalBlocker blocker(dolphinShortcut);dolphinShortcut->setChecked(!enabled);}
        configureDolphin(enabled,[this](const QJsonObject &result){if(result.contains("error"))error(result["error"].toString());});
    });
    auto *konquerorShortcut=I18n::localized(new QCheckBox,"text",[]{return GAD_TR("Ctrl+V with Gad in Konqueror");});konquerorShortcut->setObjectName("konquerorShortcut");auto *konquerorOption=commandOption(konquerorShortcut,"--konqueror-ctrl-v / --no-konqueror-ctrl-v");shortcutOptions->addWidget(konquerorOption);
    I18n::bindProperty(konquerorShortcut,"toolTip",[]{return GAD_TR("Applies to Konqueror launched with Gad. Text pastes remain native.");});
    konquerorShortcut->setChecked(QSettings().value("konquerorCtrlV",true).toBool());
    connect(konquerorShortcut,&QCheckBox::toggled,this,[](bool enabled){QSettings settings;settings.setValue("konquerorCtrlV",enabled);settings.sync();});
    auto *openKonqueror=I18n::localized(new QPushButton(QIcon::fromTheme("konqueror",style()->standardIcon(QStyle::SP_DirIcon)),QString()),"text",[]{return GAD_TR("Open Konqueror with Gad");});openKonqueror->setObjectName("openKonqueror");shortcutOptions->addWidget(openKonqueror);
    const auto konquerorLauncher=QStandardPaths::findExecutable("gad-konqueror");openKonqueror->setEnabled(!konquerorLauncher.isEmpty() && !QStandardPaths::findExecutable("konqueror").isEmpty());
    // Le module se compile depuis les sources : sans lui, ces réglages n’auraient aucun effet.
    if(konquerorLauncher.isEmpty()){konquerorOption->hide();openKonqueror->hide();}
    connect(openKonqueror,&QPushButton::clicked,this,[this,konquerorLauncher]{if(!QProcess::startDetached(konquerorLauncher,{}))error(GAD_TR("Unable to start Konqueror."));});
    auto *krusaderShortcut=I18n::localized(new QCheckBox,"text",[]{return GAD_TR("Ctrl+V with Gad in Krusader");});krusaderShortcut->setObjectName("krusaderShortcut");shortcutOptions->addWidget(commandOption(krusaderShortcut,"--krusader-ctrl-v / --no-krusader-ctrl-v"));
    krusaderShortcut->setEnabled(!QStandardPaths::findExecutable("krusader").isEmpty());
    QFile krusaderReceipt(QStandardPaths::writableLocation(QStandardPaths::GenericDataLocation)+"/gad/krusader-paste.json");
    if(krusaderReceipt.open(QIODevice::ReadOnly))krusaderShortcut->setChecked(QJsonDocument::fromJson(krusaderReceipt.readAll()).object()["enabled"].toBool());
    auto *krusaderNotice=I18n::localized(new QLabel,"text",[]{return GAD_TR("Restart Krusader after changing its shortcut. Gad pastes files into the active panel. F5 and F6 remain unchanged.");});krusaderNotice->setWordWrap(true);shortcutOptions->addWidget(krusaderNotice);
    connect(krusaderShortcut,&QCheckBox::toggled,this,[this,krusaderShortcut](bool enabled){
        {QSignalBlocker blocker(krusaderShortcut);krusaderShortcut->setChecked(!enabled);}
        configureKrusader(enabled,[this](const QJsonObject &result){if(result.contains("error"))error(result["error"].toString());});
    });
    shortcutOptions->addStretch();settingsLayout->addStretch();ratesLayout->addStretch();completionLayout->addStretch();
    settingsTabs->addTab(ratesScroll,GAD_TR("Speed limits"));settingsTabs->addTab(completionScroll,GAD_TR("Batch completion"));
    auto *exclusionsPanel=new QWidget;exclusionsPanel->setObjectName("exclusionsPanel");
    auto *exclusionsLayout=new QVBoxLayout(exclusionsPanel);setupExclusions(exclusionsLayout);
    exclusionsLayout->addWidget(commandHint("exclusions","--exclude-folder PATTERN / --exclude-file PATTERN / --clear-exclusions"));
    exclusionsLayout->addWidget(exclusionSummary);
    settingsTabs->addTab(exclusionsPanel,GAD_TR("Exclusions"));
    auto *diagnosticButton=I18n::localized(new QPushButton(QIcon::fromTheme("dialog-information",style()->standardIcon(QStyle::SP_MessageBoxInformation)),QString()),"text",[]{return GAD_TR("Transfer diagnostics…");});diagnosticButton->setObjectName("diagnosticsButton");connect(diagnosticButton,&QPushButton::clicked,this,&Window::showDiagnostics);
    I18n::bindProperty(diagnosticButton,"toolTip",[]{return GAD_TR("Explain transfer progress and waiting times.");});
    footer->addWidget(about);footer->addWidget(errorReport);footer->addWidget(diagnosticButton);footer->addStretch();footer->addWidget(summary,1);
    layout->addLayout(footer);
    setCentralWidget(body);
    setAcceptDrops(true);
    // Le systray garde un accès à Gad quand sa fenêtre est masquée et affiche le compteur de lots.
    tray = new QSystemTrayIcon(this);
    tray->setObjectName("transferTray");
    auto *trayMenu = new QMenu(this);
    auto *open = I18n::localized(trayMenu->addAction(QString()),"text",[=]{return GAD_TR("Show Gad");}); open->setIcon(QIcon::fromTheme("window",style()->standardIcon(QStyle::SP_TitleBarNormalButton)));
    connect(open, &QAction::triggered, this, [this] { showMainWindow(); });
    trayPause = I18n::localized(trayMenu->addAction(QString()),"text",[=]{return GAD_TR("Pause all");});
    connect(trayPause, &QAction::triggered, this, [this] {
        // Même règle que le bouton principal : une file seulement préparée se lance, sans pause inversée.
        if(pause->isEnabled())pause->click();
    });
    trayMenu->addSeparator();
    auto *quit = I18n::localized(trayMenu->addAction(QString()),"text",[=]{return GAD_TR("Quit Gad");}); quit->setIcon(QIcon::fromTheme("application-exit",style()->standardIcon(QStyle::SP_DialogCloseButton)));
    quit->setObjectName("quitAction");quit->setShortcut(QKeySequence(Qt::CTRL | Qt::Key_Q));addAction(quit);
    // Masquer la fenêtre laisse les transferts actifs, indépendamment de la présence du systray.
    auto *hideWindow=new QShortcut(QKeySequence(Qt::CTRL | Qt::ALT | Qt::Key_W),this);
    hideWindow->setObjectName("hideWindowShortcut");connect(hideWindow,&QShortcut::activated,this,&QWidget::hide);
    connect(quit, &QAction::triggered, this, [this] { quitRequested = true; close(); quitRequested = false; });
    tray->setContextMenu(trayMenu);
    connect(tray, &QSystemTrayIcon::activated, this, [this](QSystemTrayIcon::ActivationReason reason) {
        if (reason == QSystemTrayIcon::Trigger) {
            if (isVisible() && !isMinimized()) hide();
            else { showMainWindow(); }
        }
    });
    // KDE pilote les mêmes actions ciblées que l’interface ; la notification ne manipule pas les fichiers.
    desktopTransfers = new TransferNotifications([this](const QString &action) {
        controlDesktopTransfers(action);
    },this,QGuiApplication::platformName()!="offscreen" && QGuiApplication::platformName()!="minimal");
    desktopTransfers->setObjectName("desktopTransfers");desktopTransfers->setProgressMessage(progressMessage->isChecked());
    // Le compte à rebours garde son annulation séparée de celle des transferts.
    completionNotification=new TransferNotifications([this](const QString &action){
        if(action=="cancel")cancelCompletion();
    },this,QGuiApplication::platformName()!="offscreen" && QGuiApplication::platformName()!="minimal");
    completionNotification->setObjectName("completionNotification");
    auto *timer = new QTimer(this);timer->setObjectName("queueRefreshTimer");timer->setInterval(400);
    // Les petits renommages sont affichés vite ; les grands arbres gardent une cadence modérée pour préserver le moteur.
    connect(timer,&QTimer::timeout,this,[this,timer]{
        QElapsedTimer cost;cost.start();refresh();const auto spent=cost.elapsed();bool quick=false;
        for(const auto &value:state["jobs"].toArray()) {
            const auto job=value.toObject();const auto status=job["state"].toString();
            quick |= status==Protocol::State::Scanning ||
                (!Protocol::jobPaused(paused,job) && !job["start_required"].toBool() && !job["cancel"].toBool() && job["fast_move"].toBool() && job["entries"].toArray().size()<=2048 &&
                 (status==Protocol::State::Waiting || status==Protocol::State::Running || status==Protocol::State::Verifying));
        }
        // Sur un très gros lot, espacer les rafraîchissements selon leur durée laisse toujours
        // la plus grande partie du temps aux clics et à l’affichage.
        timer->setInterval(int(qMax<qint64>(quick?50:400,qMin<qint64>(spent*4,3000))));
    });timer->start();
    connect(tray,&QSystemTrayIcon::messageClicked,this,[this]{showMainWindow();});
    qApp->installEventFilter(this);
    I18n::onChange(tree,"headers",[transferTree]{transferTree->updateHeaderIndicators();},false);
    setupProfiles(settingsRow);
    // Le drapeau reste carré et à la hauteur des boutons voisins, sans indicateur supplémentaire.
    auto *languageButton=new QToolButton;languageButton->setObjectName("languageMenuButton");
    auto *profilesButton=findChild<QToolButton *>("profilesButton");
    languageButton->setToolButtonStyle(Qt::ToolButtonIconOnly);languageButton->setPopupMode(QToolButton::InstantPopup);
    languageButton->setStyleSheet("QToolButton::menu-indicator { image: none; width: 0px; }");
    auto *languageMenu=new QMenu(languageButton);languageMenu->setObjectName("languageMenu");languageButton->setMenu(languageMenu);settingsRow->addWidget(languageButton);
    languageActions=new QActionGroup(languageMenu);languageActions->setExclusive(true);
    auto *systemLanguage=languageMenu->addAction(QIcon::fromTheme("computer",style()->standardIcon(QStyle::SP_ComputerIcon)),QString());
    systemLanguage->setData("system");systemLanguage->setCheckable(true);languageActions->addAction(systemLanguage);
    I18n::bindProperty(systemLanguage,"text",[]{return GAD_TR("System");});
    for(const auto &entry:I18n::languages()) {
        const auto icon=entry.flag.isEmpty()?QIcon::fromTheme("preferences-desktop-locale",style()->standardIcon(QStyle::SP_FileDialogDetailedView)):QIcon(entry.flag);
        auto *action=languageMenu->addAction(icon,entry.name);action->setData(entry.locale);action->setCheckable(true);languageActions->addAction(action);
    }
    connect(languageActions,&QActionGroup::triggered,this,[this,languageButton](QAction *action){
        if(languageButton->isEnabled() && !profileApplying && !completionExecuting)setLanguage(action->data().toString());
    });
    I18n::onChange(languageButton,"flag",[this,languageButton,profilesButton]{
        const auto height=profilesButton->sizeHint().height();languageButton->setFixedSize(height,height);
        const auto extent=qMax(1,qMin(20,height-8));languageButton->setIconSize(QSize(extent,extent));
        QString label;QIcon icon;
        for(auto *action:languageActions->actions()){const bool selected=action->data().toString()==languageChoice;action->setChecked(selected);if(selected){label=action->text();icon=action->icon();}}
        const auto resolved=I18n::resolve(QLocale().name());
        for(const auto &entry:I18n::languages())if(entry.locale==resolved && !entry.flag.isEmpty()){icon=QIcon(entry.flag);break;}
        languageButton->setIcon(icon);languageButton->setAccessibleName(GAD_TR("Language"));
        languageButton->setToolTip(QString("%1: %2\n%3").arg(GAD_TR("Language"),label,GAD_TR("The language changes immediately without interrupting transfers.")));
    });
    I18n::onChange(this,"refreshLanguage",[this]{
        setLocale(QLocale());for(auto *widget:findChildren<QWidget *>())widget->setLocale(QLocale());
        refresh();
    },false);
    refresh();
    if (QGuiApplication::platformName() != "offscreen" && QGuiApplication::platformName() != "minimal") tray->show();
}

/// La validation repose sur les langues réellement chargées, indépendamment de la boîte d'options.
bool Window::languageAvailable(const QString &locale) const {
    if(!languageActions)return false;
    for(auto *action:languageActions->actions())if(action->data().toString()==locale)return true;
    return false;
}
/// Point unique de changement de langue pour le menu, les profils et la ligne de commande.
void Window::setLanguage(const QString &locale) {
    if(!languageAvailable(locale))return;
    languageChoice=locale;QSettings().setValue("language",locale);I18n::initialize(locale);
}

/// Libère les lignes avant leurs métadonnées, qui ne sont plus possédées par le widget arbre.
Window::~Window() {
    QSignalBlocker blocker(tree);
    for(auto *metadata:jobRows)if(metadata->treeWidget())tree->takeTopLevelItem(tree->indexOfTopLevelItem(metadata));
    tree->clear();qDeleteAll(jobRows);
}

/// La notification représente toute la file : sa pause partage l’état du bouton et du systray.
void Window::controlDesktopTransfers(const QString &action) {
    QJsonObject request;
    if(action==Protocol::Command::Cancel) {
        const auto ids=desktopTransfers->activeIds(engine({{"command",Protocol::Command::Status}}));
        if(ids.isEmpty())return;
        request={{"command","cancel_selection"},{"jobs",ids},{"entries",QJsonArray{}}};
    } else request={{"command",Protocol::Command::Pause},{"paused",action==Protocol::Command::Pause}};
    const auto result=engine(request);
    if(result.contains("error"))error(result["error"].toString());
    refresh();
}

/// Restaure la fenêtre et utilise, si fourni, le jeton Wayland autorisant son activation.
void Window::showMainWindow(const QString &token){
    if(!token.isEmpty())KWindowSystem::setCurrentXdgActivationToken(token);
    showNormal();raise();
    if(windowHandle())KWindowSystem::activateWindow(windowHandle());
}

/// Synchroniser l’arbre différé avant le premier affichage, puis limiter les rendus masqués.
void Window::showEvent(QShowEvent *event) {
    QMainWindow::showEvent(event);deferHiddenTree=true;if(treePending)refresh();
}
/// Une restauration depuis l’état minimisé ne produit pas toujours un nouvel événement Show.
void Window::changeEvent(QEvent *event) {
    QMainWindow::changeEvent(event);
    if(event->type()==QEvent::WindowStateChange && isVisible() && !isMinimized() && treePending)refresh();
}

/// Crée une boîte À propos non bloquante, détruite à sa fermeture.
void Window::showAbout(){
    auto *dialog = new QMessageBox(this);
    dialog->setObjectName("aboutDialog");
    dialog->setAttribute(Qt::WA_DeleteOnClose);
    I18n::bindProperty(dialog,"windowTitle",[=]{return GAD_TR("About Gad");});
    dialog->setWindowIcon(windowIcon());
    dialog->setIconPixmap(windowIcon().pixmap(128, 128));
    dialog->setTextFormat(Qt::RichText);
    I18n::bindProperty(dialog,"text",[=]{return GAD_TR("<h2>Gad</h2><p><b>G</b>estionnaire <b>A</b>vancé de <b>D</b>uplication<br>Advanced Duplication Manager</p><p>Gad, il copie. (Gad copies.)</p>");});
    const auto date = QDate::fromString(QString::fromLatin1(GAD_BUILD_DATE), Qt::ISODate);
    I18n::bindProperty(dialog,"informativeText",[=]{return Qt::convertFromPlainText(QString(GAD_TR("Version: %1\nBuild date: %2")).arg(QString::fromUtf8(GAD_VERSION),date.isValid()?QLocale().toString(date,QLocale::ShortFormat):GAD_TR("not specified")))+Documentation::html();});
    dialog->setTextInteractionFlags(Qt::TextBrowserInteraction);
    for(auto *label:dialog->findChildren<QLabel *>()) {
        label->setOpenExternalLinks(false);
        connect(label,&QLabel::linkActivated,this,[](const QString &target){const QUrl url(target);if(url.isLocalFile())QDesktopServices::openUrl(url);});
    }
    // Un bouton personnalisé évite la réécriture du libellé par QDialogButtonBox lors de LanguageChange.
    auto *close=dialog->addButton(QString(),QMessageBox::RejectRole);close->setObjectName("aboutCloseButton");
    close->setIcon(QIcon::fromTheme("window-close",style()->standardIcon(QStyle::SP_DialogCloseButton)));
    I18n::bindProperty(close,"text",[]{return GAD_TR("Close");});
    dialog->setEscapeButton(close);
    dialog->open();
}

/// Intercepte les collages de fichiers même depuis le champ Destination, tout en laissant le collage de texte habituel.
bool Window::eventFilter(QObject *object, QEvent *event){
    auto *widget = qobject_cast<QWidget *>(object);
    if (widget && (widget == this || isAncestorOf(widget)) && widget->window() == this
        && (event->type() == QEvent::ShortcutOverride || event->type() == QEvent::KeyPress)) {
        const auto *key = static_cast<QKeyEvent *>(event);
        // Ne consulter le presse-papiers, parfois lent, que pour cette touche.
        const auto *mime = key->matches(QKeySequence::Paste) ? QApplication::clipboard()->mimeData() : nullptr;
        if (mime && (mime->hasUrls() || mime->hasFormat("application/x-kde4-urilist") || mime->hasFormat("x-special/gnome-copied-files"))) {
            event->accept();
            // Maintenir Ctrl+V ne doit ajouter les fichiers qu’une fois.
            if (event->type() == QEvent::KeyPress && !key->isAutoRepeat()) pasteInto(destination->text());
            return true;
        }
    }
    return QMainWindow::eventFilter(object, event);
}

/// Annonce l’acceptation des glissements contenant des URL ; le dépôt vérifie ensuite leurs chemins.
void Window::dragEnterEvent(QDragEnterEvent *event){
    if (event->mimeData()->hasUrls()) event->acceptProposedAction();
}

/// Valide les protocoles du dépôt et soumet les sources locales ou distantes dans leur ordre.
void Window::dropEvent(QDropEvent *event){
    QStringList paths;
    for (const auto &url : event->mimeData()->urls()) {
        if (!SourceUrls::supported(url)) { error(SourceUrls::unsupportedMessage()); return; }
        paths << (url.isLocalFile()?SourceUrls::localPath(url):url.toString(QUrl::FullyEncoded));
    }
    event->setDropAction(Qt::CopyAction); event->accept(); enqueue(paths);
}

/// Masque la fenêtre si le systray est disponible ; une vraie sortie attend l’absence de transfert actif.
void Window::closeEvent(QCloseEvent *event){
    if (!quitRequested && tray->isVisible() && QSystemTrayIcon::isSystemTrayAvailable()) {
        hide(); event->ignore(); return;
    }
    bool active = resolvingSources || !sourceQueue.isEmpty();
    for (const auto &j : engine({{"command", Protocol::Command::Status}})["jobs"].toArray()) if (!finished(j.toObject()["state"].toString()) && (!j.toObject()["start_required"].toBool() || j.toObject()["state"]==Protocol::State::Scanning)) active = true;
    if (active) {
        QMessageBox::information(this, "Gad", GAD_TR("Transfers are still queued or running. Let them finish or cancel the operations before quitting."));
        event->ignore(); return;
    }
    if(profileApplying){error(GAD_TR("Settings are already being applied."));event->ignore();return;}
    const auto shutdown=engine({{"command", Protocol::Command::Shutdown}});
    if (shutdown.contains("error")) { error(shutdown["error"].toString()); event->ignore(); return; }
    closing = true; event->accept();
    QTimer::singleShot(0, qApp, &QCoreApplication::quit);
}
