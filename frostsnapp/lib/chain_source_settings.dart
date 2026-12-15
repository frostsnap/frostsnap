import 'package:flutter/material.dart';
import 'package:frostsnap/bitcoin_network_ext.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/settings.dart';

/// Per-network chain source picker.
class ChainSourceSettingsPage extends StatelessWidget {
  const ChainSourceSettingsPage({super.key});

  @override
  Widget build(BuildContext context) {
    final settings = SettingsContext.of(context)!;

    return Padding(
      padding: const EdgeInsets.all(16.0),
      child: StreamBuilder(
        stream: settings.developerSettings,
        builder: (context, snap) {
          final developerMode = snap.data?.developerMode ?? false;

          return ListView(
            children: [
              for (final network in BitcoinNetwork.supportedNetworks())
                if (network.isMainnet() || developerMode)
                  _ChainSourceCard(network: network),
            ],
          );
        },
      ),
    );
  }
}

class _ChainSourceCard extends StatefulWidget {
  final BitcoinNetwork network;

  const _ChainSourceCard({required this.network});

  @override
  State<_ChainSourceCard> createState() => _ChainSourceCardState();
}

class _ChainSourceCardState extends State<_ChainSourceCard> {
  late ChainSource selected;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    selected = SettingsContext.of(
      context,
    )!.settings.getChainSource(network: widget.network);
  }

  Future<void> choose(ChainSource? source) async {
    if (source == null || source == selected) return;
    final settings = SettingsContext.of(context)!.settings;
    try {
      await settings.setChainSource(network: widget.network, source: source);
      if (!mounted) return;
      setState(() => selected = source);
      ScaffoldMessenger.of(context).showSnackBar(
        const SnackBar(
          content: Text('Restart Frostsnap to use the new chain source'),
        ),
      );
    } catch (error) {
      if (mounted) {
        ScaffoldMessenger.of(
          context,
        ).showSnackBar(SnackBar(content: Text('$error')));
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    return Card.outlined(
      margin: const EdgeInsets.only(bottom: 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(16, 16, 16, 0),
            child: Text(
              widget.network.displayName,
              style: Theme.of(context).textTheme.titleMedium,
            ),
          ),
          RadioGroup<ChainSource>(
            groupValue: selected,
            onChanged: choose,
            child: const Column(
              children: [
                RadioListTile<ChainSource>(
                  value: ChainSource.electrum,
                  title: Text('Electrum server'),
                  subtitle: Text(
                    'Fast, and light on data. The server is told which addresses belong to this '
                    'wallet.',
                  ),
                ),
                RadioListTile<ChainSource>(
                  value: ChainSource.compactFilters,
                  title: Text('Compact block filters'),
                  subtitle: Text(
                    'No server learns which addresses are yours. Slower to sync and uses more '
                    'data.',
                  ),
                ),
              ],
            ),
          ),
          const Padding(
            padding: EdgeInsets.fromLTRB(16, 0, 16, 12),
            child: Text(
              'Takes effect when Frostsnap restarts.',
              style: TextStyle(fontStyle: FontStyle.italic),
            ),
          ),
        ],
      ),
    );
  }
}
