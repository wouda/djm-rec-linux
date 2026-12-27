class CloudSyncStatus {
  final bool enabled;
  final String state;
  final String remote;
  final String uploadMode;
  final String deleteAfterUpload;
  final String duringRecording;
  final String? activeFile;
  final double? progressPct;
  final String? transferSpeed;
  final String? eta;
  final int pendingCount;
  final int verifiedCount;
  final String? lastVerifiedFile;
  final String? lastVerifiedAt;
  final String? lastError;
  final String? circuitBreakerReason;
  final double freeDiskGb;
  final double autoPruneBelowGb;
  final List<String> warnings;
  final String updatedAtRfc3339;

  const CloudSyncStatus({
    this.enabled = false,
    this.state = 'disabled',
    this.remote = '',
    this.uploadMode = 'mastered_mp3',
    this.deleteAfterUpload = 'never',
    this.duringRecording = 'off',
    this.activeFile,
    this.progressPct,
    this.transferSpeed,
    this.eta,
    this.pendingCount = 0,
    this.verifiedCount = 0,
    this.lastVerifiedFile,
    this.lastVerifiedAt,
    this.lastError,
    this.circuitBreakerReason,
    this.freeDiskGb = 0.0,
    this.autoPruneBelowGb = 10.0,
    this.warnings = const [],
    this.updatedAtRfc3339 = '',
  });

  factory CloudSyncStatus.fromJson(Map<String, dynamic> json) {
    return CloudSyncStatus(
      enabled: json['enabled'] as bool? ?? false,
      state: json['state'] as String? ?? 'disabled',
      remote: json['remote'] as String? ?? '',
      uploadMode: json['upload_mode'] as String? ?? 'mastered_mp3',
      deleteAfterUpload: json['delete_after_upload'] as String? ?? 'never',
      duringRecording: json['during_recording'] as String? ?? 'off',
      activeFile: json['active_file'] as String?,
      progressPct: (json['progress_pct'] as num?)?.toDouble(),
      transferSpeed: json['transfer_speed'] as String?,
      eta: json['eta'] as String?,
      pendingCount: (json['pending_count'] as num?)?.toInt() ?? 0,
      verifiedCount: (json['verified_count'] as num?)?.toInt() ?? 0,
      lastVerifiedFile: json['last_verified_file'] as String?,
      lastVerifiedAt: json['last_verified_at'] as String?,
      lastError: json['last_error'] as String?,
      circuitBreakerReason: json['circuit_breaker_reason'] as String?,
      freeDiskGb: (json['free_disk_gb'] as num?)?.toDouble() ?? 0.0,
      autoPruneBelowGb: (json['auto_prune_below_gb'] as num?)?.toDouble() ?? 10.0,
      warnings: (json['warnings'] as List<dynamic>?)
              ?.map((e) => e.toString())
              .toList() ??
          const [],
      updatedAtRfc3339: json['updated_at_rfc3339'] as String? ?? '',
    );
  }

  Map<String, dynamic> toJson() => {
        'enabled': enabled,
        'state': state,
        'remote': remote,
        'upload_mode': uploadMode,
        'delete_after_upload': deleteAfterUpload,
        'during_recording': duringRecording,
        'active_file': activeFile,
        'progress_pct': progressPct,
        'transfer_speed': transferSpeed,
        'eta': eta,
        'pending_count': pendingCount,
        'verified_count': verifiedCount,
        'last_verified_file': lastVerifiedFile,
        'last_verified_at': lastVerifiedAt,
        'last_error': lastError,
        'circuit_breaker_reason': circuitBreakerReason,
        'free_disk_gb': freeDiskGb,
        'auto_prune_below_gb': autoPruneBelowGb,
        'warnings': warnings,
        'updated_at_rfc3339': updatedAtRfc3339,
      };
}
