#pragma once
// Constantes Qt issues du même manifeste que les types Rust générés par build.rs.
#include <QtCore>
namespace Protocol {
namespace State {
#define GAD_PROTOCOL_VERSION(number)
#define GAD_COMMAND(name, wire)
#define GAD_STATE(name, wire, terminal) inline constexpr auto name = #wire;
#include "protocol.def"
#undef GAD_STATE
#undef GAD_COMMAND
#undef GAD_PROTOCOL_VERSION
}
namespace Command {
#define GAD_PROTOCOL_VERSION(number) inline constexpr int Version = number;
#define GAD_STATE(name, wire, terminal)
#define GAD_COMMAND(name, wire) inline constexpr auto name = #wire;
#include "protocol.def"
#undef GAD_STATE
#undef GAD_COMMAND
#undef GAD_PROTOCOL_VERSION
}
/// Le même indicateur de terminaison sert aux notifications, à la fermeture et à l’affichage.
inline bool terminal(const QString &value) {
#define GAD_PROTOCOL_VERSION(number)
#define GAD_COMMAND(name, wire)
#define GAD_STATE(name, wire, stopped) if(value == State::name)return stopped;
#include "protocol.def"
#undef GAD_STATE
#undef GAD_COMMAND
#undef GAD_PROTOCOL_VERSION
    return false;
}
/// Le lot attend-il à cause d’une pause ? Une ligne reprise seule avance malgré la pause globale.
inline bool jobPaused(bool globalPause,const QJsonObject &job) {
    if(job["paused"].toBool())return true;
    if(!globalPause || job["resumed"].toBool())return false;
    for(const auto &value:job["entries"].toArray()) {
        const auto e=value.toObject();const auto s=e["state"].toString();
        if(e["resumed"].toBool() && !e["paused"].toBool() && !e["cancel"].toBool() && e["kind"]!="directory" && s!=State::Skipped && !terminal(s))return false;
    }
    return true;
}
/// Un dossier suit l’activité de son lot ; un fichier suit sa propre reprise.
inline bool rowPaused(bool globalPause,const QJsonObject &job,const QJsonObject &e) {
    if(job["paused"].toBool() || e["paused"].toBool())return true;
    if(!globalPause || job["resumed"].toBool())return false;
    return e["kind"]=="directory"?jobPaused(globalPause,job):!e["resumed"].toBool();
}
}
