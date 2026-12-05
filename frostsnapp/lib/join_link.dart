import 'package:frostsnap/src/rust/api/nostr.dart';

/// The kinds of `frostsnap://…` invite links the app knows how to
/// join. Each variant maps to exactly one downstream flow — see
/// `wallet_add.dart`'s `JoinLinkPage` for the branch.
enum LinkKind {
  /// `frostsnap://channel/<secret>/<creation event id>` — join a shared wallet channel.
  channel,

  /// `frostsnap://keygen/<secret>/<host pubkey>` — join an in-flight remote keygen.
  /// Consumed by the keygen-join path in `OrgKeygenPage`.
  keygen,

  /// `frostsnap://recovery/<secret>/<leader pubkey>` — join a remote recovery lobby.
  /// Consumed by `NostrClient.joinRemoteRecoveryLobby`.
  recovery,

  /// Any string that doesn't start with a supported prefix.
  unknown,
}

const oldLinkMessage =
    'This link comes from an older version of Frostsnap. Ask the sender for '
    'a new link.';
const damagedLinkMessage =
    'This link is incomplete or damaged. Copy the whole link and paste it '
    'again.';

/// A join link as the Rust parsers read it, before anything connects.
class JoinLink {
  final LinkKind kind;

  /// The keygen host or the recovery leader that the link names.
  final PublicKey? host;

  /// Why the link can't be used, in words for the user.
  final String? problem;

  const JoinLink._(this.kind, {this.host, this.problem});

  bool get usable => kind != LinkKind.unknown && problem == null;
}

final _parsers = <LinkKind, PublicKey? Function(String)>{
  LinkKind.channel: (link) {
    parseFrostsnapLink(link: link);
    return null;
  },
  LinkKind.keygen: (link) => parseKeygenLink(link: link).host,
  LinkKind.recovery: (link) => parseRecoveryLink(link: link).host,
};

/// Reads [url] with the Rust parsers. The prefix decides the kind, so a damaged link still
/// says what it was meant for. Whitespace around the link is ignored.
JoinLink readJoinLink(String url) {
  for (final MapEntry(key: kind, value: parse) in _parsers.entries) {
    try {
      return JoinLink._(kind, host: parse(url));
    } on InviteLinkError catch (e) {
      if (e == InviteLinkError.wrongPrefix) continue;
      return JoinLink._(
        kind,
        problem: e == InviteLinkError.legacy
            ? oldLinkMessage
            : damagedLinkMessage,
      );
    }
  }
  return const JoinLink._(LinkKind.unknown);
}

/// The host or leader of a lobby didn't turn up on the relays in time, so the lobby can't be
/// found. The join page offers Retry and Leave.
class LobbyNotFound implements Exception {
  const LobbyNotFound();

  @override
  String toString() => "Frostsnap can't find this lobby.";
}

/// The kind of `frostsnap://…` link [url] is, damaged or not.
LinkKind classifyJoinLink(String url) => readJoinLink(url).kind;
