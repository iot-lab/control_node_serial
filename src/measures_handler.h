/*******************************************************************************
# This file is a part of IoT-LAB gateway_code
# Copyright (C) 2015 INRIA (Contact: admin@iot-lab.info)
# Contributor(s) : see AUTHORS file
#
# This software is governed by the CeCILL license under French law
# and abiding by the rules of distribution of free software.  You can  use,
# modify and/ or redistribute the software under the terms of the CeCILL
# license as circulated by CEA, CNRS and INRIA at the following URL
# http://www.cecill.info.
#
# As a counterpart to the access to the source code and  rights to copy,
# modify and redistribute granted by the license, users are provided only
# with a limited warranty  and the software's author,  the holder of the
# economic rights,  and the successive licensors  have only  limited
# liability.
#
# The fact that you are presently reading this means that you have had
# knowledge of the CeCILL license and that you accept its terms.
*******************************************************************************/

#ifndef MEASURES_HANDLER_H
#define MEASURES_HANDLER_H

#include <stddef.h>

#include "json_measures.h"

/*
 * Start the measures outputs
 *
 * oml_config_file_path: OML configuration, NULL for no OML output
 * json_paths: JSON lines file of each stream, NULL for no file
 * socket_addr: "host:port" streaming socket, NULL for no streaming
 * stream_period_ms: streamed consumption downsampling period, 0 for none
 *
 * Return 0 on success, -1 if a JSON output can't be started
 */
int measures_handler_start(int print_measures, char *oml_config_file_path,
        const char *json_paths[JSON_STREAMS_NUM], const char *socket_addr,
        uint32_t stream_period_ms);
int handle_measure_pkt(unsigned char *data, size_t len);
void measures_handler_stop(void);


#endif // MEASURES_HANDLER_H
