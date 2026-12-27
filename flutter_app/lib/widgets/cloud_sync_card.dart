import 'package:flutter/material.dart';
import '../models/cloud.dart';

class CloudSyncCard extends StatelessWidget {
  final CloudSyncStatus status;
  final VoidCallback? onSyncNow;

  const CloudSyncCard({
    super.key,
    required this.status,
    this.onSyncNow,
  });

  @override
  Widget build(BuildContext context) {
    final badgeColor = switch (status.state) {
      'uploading' || 'mastering' => Colors.cyanAccent,
      'tripped' || 'error' => Colors.redAccent,
      'paused_recording' => Colors.amberAccent,
      'idle' => Colors.greenAccent,
      _ => Colors.grey,
    };

    return Card(
      color: const Color(0xFF141820),
      margin: const EdgeInsets.symmetric(vertical: 8),
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                const Text(
                  'CLOUD AUTO-UPLOAD',
                  style: TextStyle(
                    fontWeight: FontWeight.bold,
                    letterSpacing: 1.1,
                    color: Colors.white70,
                  ),
                ),
                Text(
                  status.enabled ? status.state.toUpperCase() : 'DISABLED',
                  style: TextStyle(
                    fontWeight: FontWeight.bold,
                    color: badgeColor,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 8),
            Text(
              'Mode: ${status.uploadMode}  •  Verified: ${status.verifiedCount}  •  Free Disk: ${status.freeDiskGb.toStringAsFixed(1)} GB',
              style: const TextStyle(color: Colors.white60, fontSize: 12),
            ),
            if (status.remote.isNotEmpty) ...[
              const SizedBox(height: 4),
              Text(
                'Remote: ${status.remote}',
                style: const TextStyle(color: Colors.white54, fontSize: 12),
              ),
            ],
            if (status.circuitBreakerReason != null &&
                status.circuitBreakerReason!.isNotEmpty) ...[
              const SizedBox(height: 6),
              Text(
                'Circuit-Breaker: ${status.circuitBreakerReason}',
                style: const TextStyle(color: Colors.amberAccent, fontSize: 12),
              ),
            ],
            if (status.lastError != null && status.lastError!.isNotEmpty) ...[
              const SizedBox(height: 6),
              Text(
                'Error: ${status.lastError}',
                style: const TextStyle(color: Colors.redAccent, fontSize: 12),
              ),
            ],
            if (onSyncNow != null && status.enabled) ...[
              const SizedBox(height: 10),
              Align(
                alignment: Alignment.centerRight,
                child: ElevatedButton(
                  onPressed: onSyncNow,
                  child: const Text('Sync Now'),
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }
}
