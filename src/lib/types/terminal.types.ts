import type { Channel } from '@tauri-apps/api/core';
import type { MappingOperationOutcome, PortMappingDirection } from './adb.types.ts';

/** Rust SessionId/ExecutionId are serialized as canonical decimal strings. */
export type TerminalId = string;
export type TerminalRevision = string;
export type TerminalSequence = string;

export type TerminalSessionKind =
	'globalAdbConsole' | 'deviceAdbConsole' | 'localInteractiveShell' | 'interactiveAndroidShell';
export type TerminalSessionLifecycle = 'idle' | 'executing' | 'closing';
export type TerminalCleanupState = 'running' | 'cancellationRequested' | 'completed' | 'unresolved';

export type TerminalExecutionOutcome =
	| 'completed'
	| 'failed'
	| 'cancelled'
	| 'outputDeliveryFailed'
	| 'outputLimitExceeded'
	| 'invalidated'
	| 'temporarilyUnavailable'
	| 'targetInvalidated'
	| 'targetTemporarilyUnavailable'
	| 'serverAdmissionFailed'
	| 'runtimeUnavailable'
	| 'serverUnavailable'
	| 'serverIncompatible'
	| 'trackerUnavailable'
	| 'operationInProgress'
	| 'unsupportedCapability'
	| 'capabilityFailed'
	| 'connectionFailed'
	| 'protocolFailed'
	| 'missingExitStatus'
	| 'timedOut'
	| 'mappingMutationSettling'
	| { remoteExitCode: number }
	| { mappingMutation: { direction: PortMappingDirection; outcome: MappingOperationOutcome } };

export type TerminalDeliveryFailure =
	| 'consumerAbandoned'
	| 'consumerStalled'
	| 'managerShutdown'
	| 'outputLimitExceeded'
	| 'workerFailed';

export type TerminalDeliveryOutcome =
	| { state: 'pending' }
	| { state: 'completed' }
	| { state: 'failed'; reason: TerminalDeliveryFailure };

export type DeviceInvalidationReason =
	| 'deviceRemoved'
	| 'transportChanged'
	| 'authorizationLost'
	| 'deviceNotReady'
	| 'ambiguousIdentity'
	| 'deviceContinuityLost'
	| 'trackerContinuityLost'
	| 'serverRestarted'
	| 'serverContinuityLost';

export type DeviceAvailabilityReason =
	'trackerUnavailable' | 'serverUnavailable' | 'serverIncompatible';

export type DeviceBindingStatus =
	| { state: 'valid' }
	| { state: 'temporarilyUnavailable'; reason: DeviceAvailabilityReason }
	| { state: 'invalidated'; reason: DeviceInvalidationReason };

export interface DeviceBindingSnapshot {
	serial: string;
	transportId: number;
	status: DeviceBindingStatus;
}

export interface TerminalExecutionSnapshot {
	id: TerminalId;
	cleanup: TerminalCleanupState;
	outcome: TerminalExecutionOutcome | null;
	delivery: TerminalDeliveryOutcome;
}

export interface TerminalSessionSnapshot {
	id: TerminalId;
	kind: TerminalSessionKind;
	lifecycle: TerminalSessionLifecycle;
	latestExecution: TerminalExecutionSnapshot | null;
	deviceBinding: DeviceBindingSnapshot | null;
}

export interface TerminalMetadataSnapshot {
	revision: TerminalRevision;
	sessions: TerminalSessionSnapshot[];
}

export interface TerminalConsumerLease {
	consumerId: string;
	leaseMs: number;
}

export interface TerminalOutputSubscription {
	consumerId: string;
	sessionId: TerminalId;
	executionId: TerminalId;
	firstSequence: TerminalSequence;
}

export type TerminalOutputChannel = 'workbench' | 'stdout' | 'stderr' | 'terminal';

export interface TerminalDataMessage {
	kind: 'data';
	channel: TerminalOutputChannel;
	bytes: number[];
}

export interface TerminalFinishedMessage {
	kind: 'finished';
	cleanup: TerminalCleanupState;
	outcome: TerminalExecutionOutcome | null;
	delivery: TerminalDeliveryOutcome;
}

export interface TerminalOutputEnvelope {
	consumerId: string;
	sessionId: TerminalId;
	executionId: TerminalId;
	sequence: TerminalSequence;
	message: TerminalDataMessage | TerminalFinishedMessage;
}

export interface TerminalOutputAcknowledgement {
	consumerId: string;
	sessionId: TerminalId;
	executionId: TerminalId;
	sequence: TerminalSequence;
}

export interface TerminalStartExecutionRequest {
	consumerId: string;
	sessionId: TerminalId;
	command: string;
}

export interface LocalShellAvailability {
	supported: boolean;
}

export interface CreateLocalTerminalSessionRequest {
	consumerId: string;
	rows: number;
	columns: number;
}

export interface CreateAndroidShellTerminalSessionRequest {
	consumerId: string;
	serial: string;
	transportId: number;
	rows: number;
	columns: number;
}

export interface WriteTerminalInputRequest {
	consumerId: string;
	sessionId: TerminalId;
	executionId: TerminalId;
	bytes: number[];
}

export interface TerminalInputAcceptance {
	sequence: TerminalSequence;
	acceptedBytes: number;
}

export interface ResizeTerminalRequest {
	consumerId: string;
	sessionId: TerminalId;
	executionId: TerminalId;
	rows: number;
	columns: number;
}

export type TerminalResizeResult = 'queued' | 'unchanged';

export type TerminalIpcError =
	| { kind: 'manager'; details: TerminalError }
	| { kind: 'invalidConsumer' }
	| { kind: 'invalidAcknowledgement' }
	| { kind: 'wrongWebview' }
	| { kind: 'shuttingDown' };

export type TerminalError =
	| { kind: 'shuttingDown' }
	| { kind: 'sessionLimit' }
	| { kind: 'invalidSession' }
	| { kind: 'sessionClosing' }
	| { kind: 'executionBusy' }
	| { kind: 'invalidExecution' }
	| { kind: 'cleanupUnresolved' }
	| { kind: 'unsupportedPlatform' }
	| { kind: 'emptyInput' }
	| { kind: 'inputTooLarge' }
	| { kind: 'inputBackpressure' }
	| { kind: 'inputClosed' }
	| { kind: 'invalidTerminalSize' }
	| { kind: 'interactiveShellUnavailable' }
	| { kind: 'interactiveAndroidShellAlreadyOpen' }
	| { kind: 'outputChunkTooLarge' }
	| { kind: 'outputPlanTooLarge' }
	| {
			kind: 'invalidCommand';
			details: {
				kind: 'empty' | 'tooLong' | 'unsupported' | 'invalidArguments' | 'explicitDeviceSelection';
			};
	  }
	| { kind: 'wrongSessionScope' }
	| { kind: 'deviceBinding'; details: DeviceBindingError };

export type DeviceBindingError =
	| { kind: 'serverUnavailable' }
	| { kind: 'operationInProgress' }
	| { kind: 'trackerUnavailable' }
	| { kind: 'invalidTarget' }
	| { kind: 'targetNotFound' }
	| { kind: 'targetAmbiguous' }
	| { kind: 'targetUnauthorized' }
	| { kind: 'targetUnavailable' }
	| { kind: 'temporarilyUnavailable'; details: DeviceAvailabilityReason }
	| { kind: 'invalidated'; details: DeviceInvalidationReason };

export type TerminalCloseOutcome = 'closed' | 'alreadyClosed' | 'cleanupUnresolved';

export type TerminalOutputChannelHandle = Channel<TerminalOutputEnvelope>;
