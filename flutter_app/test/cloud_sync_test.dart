import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:djm_companion/models/cloud.dart';
import 'package:djm_companion/widgets/cloud_sync_card.dart';

void main() {
  test('CloudSyncStatus roundtrips JSON cleanly', () {
    final jsonMap = {
      'enabled': true,
      'state': 'uploading',
      'remote': 'gdrive:DJM-Recordings',
      'upload_mode': 'mastered_mp3',
      'delete_after_upload': 'never',
      'during_recording': 'upload_only',
      'verified_count': 4,
      'free_disk_gb': 18.5,
      'auto_prune_below_gb': 10.0,
      'circuit_breaker_reason': null,
      'warnings': ['NVMe none scheduler'],
    };

    final status = CloudSyncStatus.fromJson(jsonMap);
    expect(status.enabled, isTrue);
    expect(status.state, 'uploading');
    expect(status.uploadMode, 'mastered_mp3');
    expect(status.verifiedCount, 4);
    expect(status.freeDiskGb, 18.5);
    expect(status.toJson()['remote'], 'gdrive:DJM-Recordings');
  });

  testWidgets('CloudSyncCard displays state, disk headroom, and circuit-breaker warning',
      (WidgetTester tester) async {
    var tapped = false;
    const status = CloudSyncStatus(
      enabled: true,
      state: 'tripped',
      remote: 'gdrive:DJM-Recordings',
      uploadMode: 'mastered_mp3',
      verifiedCount: 7,
      freeDiskGb: 12.4,
      circuitBreakerReason: 'ALSA xrun detected during live sync (+1 xrun(s))',
    );

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: CloudSyncCard(
            status: status,
            onSyncNow: () => tapped = true,
          ),
        ),
      ),
    );

    expect(find.text('CLOUD AUTO-UPLOAD'), findsOneWidget);
    expect(find.text('TRIPPED'), findsOneWidget);
    expect(find.textContaining('Verified: 7'), findsOneWidget);
    expect(find.textContaining('12.4 GB'), findsOneWidget);
    expect(find.textContaining('ALSA xrun detected'), findsOneWidget);

    await tester.tap(find.text('Sync Now'));
    expect(tapped, isTrue);
  });
}
